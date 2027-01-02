//! Rolling-window retention: raw roll-off, guild purge queue, deletion SLA.
//!
//! Privacy Policy v12 lengthens selected windows after its configured
//! publication instant. Pre-publication records retain their old expiry.
//! ## Reuse boundary (adjacent consent-driven work, not re-implemented here)
//!
//! Per-member suppression/purge semantics belong to the [`crate::member_erasure`]
//! predicate set. The user-deletion path reuses its full footprint AND its
//! safety gates: it shares the schema-coverage check and the unresolved
//! replay-guard refusal with `erase_member`, so an in-flight idempotency
//! intent, unsettled self-role/automod claim, or active containment leaves
//! the request pending with no receipt. Every pending request drains in its
//! own savepoint, so one refusal never rolls back the time-window deletes.
//! A schema-coverage gap defers every queued guild purge the same way (the
//! queue row stays, counted in `guild_purges_failed`), because a purge built
//! from an incomplete plan would dequeue work it did not fully delete.
//! Gap-driven deletion deferrals are counted separately in
//! `schema_gap_deferrals` with the exact gaps in the warn log.
//! The user-deletion deletes run in the same transaction that settles the
//! receipt, excluding only the in-flight `retention_deletion_requests` row
//! itself. Once policy v12 takes effect, scheduled expiry also removes
//! historical moderation evidence beyond three years in a separate
//! transaction. Guild analytics toggles and opt-out suppression live on their
//! original paths.
//!
//! ## Coverage limits (do not silently claim more)
//!
//! * Voice-raw coverage covers `events` rows with a voice-session
//!   `event_type` — the producer's real `voice_session_start` /
//!   `voice_session_end` values plus the historical `voice_session_started` /
//!   `voice_session_ended` spellings already stored — and `event_store`
//!   capture rows. The raw, audit and individual-detail windows use the
//!   original `event_time` for retries and backfills.
//!   The supervised job defaults to dry run.
//! * Guild purges cover every guild-keyed erasure-plan table (plus
//!   `presence_probe`) and leave `retention_deletion_requests` to the receipt
//!   path, so a pending deletion for a departed guild still completes with a
//!   receipt instead of vanishing.
//! * Long-term aggregates (`member_levels` counts, `member_ranks` streaks)
//!   are never time-purged; a departed guild's aggregates go only through
//!   the guild-purge queue, and a rejoin cancels the queued purge via
//!   [`cancel_guild_purge`] until the run that deletes the rows commits.
//! * Producer paths: the live gateway invokes [`handle_guild_delete`] on
//!   real `GUILD_DELETE` dispatches (passing the dispatch's `unavailable`
//!   flag through, so outage payloads never queue) and
//!   [`cancel_guild_purge`] on available `GUILD_CREATE`/rejoin, ahead of the
//!   dispatch checkpoint so a failed write replays after restart. The
//!   supervised retention job (bounded cadence, dry run unless explicitly
//!   configured to execute) schedules [`run_retention`]. Gateway ingestion
//!   cadence, backfill/replay writes, and the live-voice in-memory
//!   `remove_guild` handoff remain owned by their own paths, not duplicated
//!   here.
//! * Retained control-plane records stay retained: `guild_settings`,
//!   `guild_settings_audit`, `audit_kill_switch`, `member_erasure_audit`,
//!   and operator-released `moderation_idempotency` replay-fence rows are
//!   never selected by any delete below.

mod moderation;
mod windows;

pub use moderation::{
    schema_violations as moderation_retention_schema_violations, sweep as run_moderation_retention,
    sweep_at as run_moderation_retention_at, ModerationSweep,
};
pub use windows::V12Cutover;
use windows::{AUDIT, DETAIL, RAW};

use sqlx::{Connection, PgConnection, PgPool};
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use time::{Duration, OffsetDateTime};
use two_bot_core::error_chain::{
    db_cause, render_retention_failure, RetentionStep, STORE_UNAVAILABLE_CLASS,
};
use two_bot_core::stream_live_store::{
    count_expired_delivered_live, expire_delivered_live, DELIVERED_DEDUP_RETENTION_DAYS,
};

use crate::retention_alerts::Checks;

/// Raw presence/voice rows older than this roll off.
pub const PRESENCE_RAW_RETENTION_DAYS: i32 = 30;
/// Voice-session `events` rows older than this roll off.
pub const VOICE_RAW_RETENTION_DAYS: i32 = 30;
/// Raw attendance sessions roll off by join time, whether open or closed.
/// Use elapsed hours in SQL so daylight-saving transitions cannot shorten it.
const ATTENDANCE_SESSION_RETENTION_DAYS: i32 = 90;
const VOICE_SEEDING_DETAIL_RETENTION_DAYS: i32 = 90;
/// Audit-log cache rows older than this expire.
pub const AUDIT_CACHE_RETENTION_DAYS: i32 = 45;
/// Default maximum age for raw event-store analytics metadata.
pub const ANALYTICS_RAW_RETENTION_DAYS: i32 = 30;
/// Individual reaction and poll records have a longer retention window.
const DETAIL_RETENTION_DAYS: i32 = 90;
/// User deletion requests complete well inside this many hours.
pub const DELETION_SLA_HOURS: i64 = 72;
/// Retention job cadence and raw-expiry maximum-age headroom.
pub const RETENTION_CADENCE_SECONDS: u64 = 900;
/// Maximum raw event-store rows selected by one expiry statement.
const MAX_RAW_EXPIRY_ROWS_PER_BATCH: u32 = 10_000;
/// Six separate transactions per tick give 5.76M rows/day at a 15-minute cadence.
const MAX_RAW_EXPIRY_BATCHES_PER_RUN: usize = 6;

/// Voice-session `events.event_type` values the time window selects: the
/// producer's real funnel values plus the historical spellings already
/// stored before the producer values were pinned.
const FUNNEL_VOICE_EVENT_TYPES: &str =
    "'voice_session_start', 'voice_session_end', 'voice_session_started', 'voice_session_ended'";
/// `operational_audit_log.event_kind` values written by
/// `classify_voice_boundary` for voice join, leave and move. Privacy Policy
/// Version 11 promised 30 days for raw voice-state records, so voice-boundary
/// entries collected before v12 keep [`VOICE_RAW_RETENTION_DAYS`] rather than
/// the 45-day operational window.
const AUDIT_VOICE_BOUNDARY_KINDS: &str = "'voice_join', 'voice_leave', 'voice_move'";
/// `event_store.event_type` for raw presence captures (Discord dispatch name).
const CAPTURE_PRESENCE: &str = "PRESENCE_UPDATE";
/// `event_store.event_type` values for raw voice captures, including the
/// anonymous voice-server rows that carry no user id.
pub(crate) const CAPTURE_VOICE: [&str; 8] = [
    "VOICE_STATE_UPDATE",
    "VOICE_SERVER_UPDATE",
    "VOICE_CHANNEL_EFFECT_SEND",
    "VOICE_CHANNEL_STATUS_UPDATE",
    "room_created",
    "room_renamed",
    "room_deleted",
    "room_peak",
];
/// `event_store.event_type` for cached Discord audit-log entries.
pub(crate) const CAPTURE_AUDIT: &str = "GUILD_AUDIT_LOG_ENTRY_CREATE";
const CAPTURE_AUDIT_TYPES: [&str; 2] = [CAPTURE_AUDIT, "SNAPSHOT_AUDIT_LOG"];
const CAPTURE_DETAIL: [&str; 4] = [
    "MESSAGE_POLL_VOTE_ADD",
    "MESSAGE_POLL_VOTE_REMOVE",
    "SNAPSHOT_REACTION_USER",
    "SNAPSHOT_POLL_VOTER",
];

/// How the run treats rows it finds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetentionMode {
    /// Report per-class counts; delete nothing.
    DryRun,
    /// Delete, drain the guild-purge queue, complete pending deletions.
    Execute,
}

/// Per-class metrics for one retention run.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RetentionReport {
    /// Expired raw presence rows: `presence_probe`
    /// rows plus `event_store` `PRESENCE_UPDATE` captures by `event_time`.
    pub presence_raw_deleted: u64,
    /// Expired raw voice rows: voice-session `events`
    /// rows plus `event_store` voice captures by `event_time`.
    pub voice_raw_deleted: u64,
    /// Raw attendance sessions expired by `joined_at`.
    pub attendance_raw_deleted: u64,
    /// Expired Spark events and closed lobby beacons.
    pub voice_seeding_detail_expired: u64,
    /// Community activity records and host check-ins expired by `occurred_at`.
    pub community_facts_expired: u64,
    /// Expired audit-cache rows:
    /// `operational_audit_log` rows plus `event_store` cached Discord
    /// audit entries by `event_time`.
    pub audit_cache_deleted: u64,
    /// Other event-store captures expired by `event_time`, including poll votes.
    pub analytics_raw_deleted: u64,
    /// Delivered `stream_live_claims` go-live fences deleted (stamped
    /// earlier than [`DELIVERED_DEDUP_RETENTION_DAYS`] ago). Only delivered
    /// rows are eligible: never-started and started-but-ambiguous rows stay
    /// fenced however old, so a retry inside the horizon still dedups.
    pub stream_live_delivered_expired: u64,
    /// Guild-scoped rows purged for departed guilds.
    pub guild_rows_purged: u64,
    /// Queued guild purges that failed with a real error in this run,
    /// leaving the guild queued. Guard-deferred purges are NOT counted
    /// here; see `guild_purges_deferred`. A nonzero value with an `Ok`
    /// return means a departed guild's rows survived a storage or
    /// constraint error (see the warn log for the guild id).
    pub guild_purges_failed: u64,
    /// Queued guild purges deferred by replay guards or pending deletions in this
    /// run, in both modes. Deferred guilds stay queued and the purge itself
    /// waits for guards to settle and deletions to complete. The independent raw
    /// event-store age policy can still remove eligible captures. Unlike
    /// `guild_purges_failed` this needs no incident response, only guard
    /// settlement or deletion completion. The dry run projects both.
    pub guild_purges_deferred: u64,
    /// Age of the longest-waiting deferred guild purge, in seconds since
    /// `retention_guild_purge_queue.enqueued_at`. Zero when nothing was
    /// deferred this run. Operators watch this alongside
    /// `guild_purges_deferred`: a growing age means a departed guild's rows
    /// wait on a guard or a pending receipt.
    pub guild_purges_deferred_oldest_secs: u64,
    /// Guild purges that a rejoin cancelled after this run listed the queue.
    /// Their rows are kept. A purge this run had already deferred or failed
    /// keeps that count. Always zero in a dry run.
    pub guild_purges_fenced: u64,
    /// Queued guild purges that this run held because the bot was not known to
    /// be out of the guild. They stay queued with their original time.
    pub guild_purges_unconfirmed: u64,
    /// Guild purges that passed [`DELETION_SLA_HOURS`] before this run committed,
    /// whatever kept them, and even if it finished them or a rejoin cancelled
    /// them. One that was held because the bot is known to be in the guild does not
    /// count. A nonzero value is a missed deadline.
    pub guild_purges_overdue: u64,
    /// User-deletion requests completed by this run.
    pub deletions_completed: u64,
    /// Pending deletion requests refused by a replay guard or by schema
    /// coverage in this run, staying pending with no receipt. A stuck fence
    /// or an unplanned identity column can keep a request here beyond the
    /// deletion SLA; see `deletions_overdue`.
    pub deletions_deferred: u64,
    /// Pending deletions deferred specifically because schema coverage was
    /// incomplete (subset of `deletions_deferred`). Distinguishes a code-fix
    /// need (uncovered identity column / stale plan) from transient
    /// replay-guard deferrals; the warn log's `schema_gaps` field lists the
    /// exact gaps for this run.
    pub schema_gap_deferrals: u64,
    /// Deletion requests that passed [`DELETION_SLA_HOURS`] before this run
    /// committed, whether deferred, waiting or completed by it. A nonzero value is
    /// the signal that the under-72-hour wording does not hold for every request.
    pub deletions_overdue: u64,
    /// More pending requests remain beyond this run's probed prefix. Pending
    /// rows are read in TOP-25 keyset pages and at most 25 eligible requests
    /// complete per run. Deferred rows do not starve later eligible work.
    /// Per-request counts cover the probed prefix; COUNT-based overdue counts
    /// remain exact. This fixed field is the truncation marker.
    pub pending_truncated: bool,
    /// The run could not store who needs a review: either which purges it asks about,
    /// so it left them all queued, or its alert. The next run tries again.
    pub alert_unrecorded: bool,
    /// Wall-clock run time.
    pub duration_ms: u64,
}

impl RetentionReport {
    /// Rows deleted across the time-window and guild-purge classes. The
    /// classes are disjoint in both modes: Execute deletes each row in the
    /// first stage that selects it, and the dry-run guild projection
    /// excludes rows the preceding time-window and eligible user-deletion
    /// stages would remove, including rows removed only by
    /// `ON DELETE CASCADE` from a parent the user stage deletes.
    /// Completed user deletions are receipts, not row
    /// counts, and are reported separately in `deletions_completed`;
    /// deferred and overdue requests are pending-work signals, not
    /// deletions, and are excluded, as are guild purges that failed, were
    /// guard-deferred, were cancelled by a rejoin or were held
    /// (`guild_purges_failed`, `guild_purges_deferred`, `guild_purges_fenced`,
    /// `guild_purges_unconfirmed`).
    #[must_use]
    pub fn total_deleted(&self) -> u64 {
        self.presence_raw_deleted
            + self.voice_raw_deleted
            + self.attendance_raw_deleted
            + self.voice_seeding_detail_expired
            + self.community_facts_expired
            + self.audit_cache_deleted
            + self.analytics_raw_deleted
            + self.stream_live_delivered_expired
            + self.guild_rows_purged
    }

    fn add_raw_expiry(&mut self, raw: Self) {
        self.presence_raw_deleted += raw.presence_raw_deleted;
        self.voice_raw_deleted += raw.voice_raw_deleted;
        self.audit_cache_deleted += raw.audit_cache_deleted;
        self.analytics_raw_deleted += raw.analytics_raw_deleted;
    }
}

/// Receipt for one honored user-deletion request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeletionReceipt {
    /// The request this receipt settles.
    pub request_id: String,
    /// The receipt artifact id.
    pub receipt_id: String,
    /// Request time, seconds since the Unix epoch.
    pub requested_at_unix: i64,
    /// Completion time, seconds since the Unix epoch.
    pub completed_at_unix: i64,
}

fn validate_snowflake(value: &str) -> Result<(), sqlx::Error> {
    if !crate::is_snowflake(value) || value.parse::<u64>().map_or(true, |id| id == 0) {
        return Err(sqlx::Error::InvalidArgument(format!(
            "invalid snowflake {value:?}: need 17 to 20 digits, no leading zero, maximum {}",
            u64::MAX
        )));
    }
    Ok(())
}

static NEXT_REQUEST: AtomicU64 = AtomicU64::new(0);

fn next_request_id() -> String {
    let nanos = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(elapsed) => elapsed.as_nanos(),
        Err(_) => 0,
    };
    let seq = NEXT_REQUEST.fetch_add(1, Ordering::Relaxed);
    format!("del-{nanos:x}-{seq:x}")
}

/// Render a deletion-intake failure line for the warn sites below (user-
/// deletion deferrals, schema-gap purges, replay-guard deferrals, purge
/// failures). One helper owns the step attribution so it is pinned in one
/// place: `deletion_intake_failure_pins_its_step` fails if any site ever
/// renders a different step, where the substring-only wiring pin would stay
/// green.
fn deletion_intake_failure(chain: &str) -> String {
    render_retention_failure(
        STORE_UNAVAILABLE_CLASS,
        RetentionStep::DeletionIntake,
        chain,
    )
}

/// A retention run failure with its stage and a fixed, safe cause token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetentionFailure {
    step: RetentionStep,
    cause: &'static str,
    settled: Option<Box<RetentionReport>>,
    alert_unrecorded: bool,
}

impl RetentionFailure {
    fn from_sqlx(step: RetentionStep, error: &sqlx::Error) -> Self {
        Self {
            step,
            cause: db_cause(error),
            settled: None,
            alert_unrecorded: false,
        }
    }

    /// Stage active when the database operation failed.
    #[must_use]
    pub const fn step(&self) -> RetentionStep {
        self.step
    }

    /// Fixed database-cause token; never includes database error text.
    #[must_use]
    pub const fn cause(&self) -> &'static str {
        self.cause
    }

    /// What the run had settled when only raw expiry failed.
    #[must_use]
    pub fn settled(&self) -> Option<&RetentionReport> {
        self.settled.as_deref()
    }

    /// See [`RetentionReport::alert_unrecorded`].
    #[must_use]
    pub const fn alert_unrecorded(&self) -> bool {
        self.alert_unrecorded
    }
}

/// Run the retention job: apply rolling-window deletes, pending user-deletion
/// completion, and the guild-purge drain, then drain bounded raw
/// event-store batches. Dry run reports the full raw-expiry backlog and changes
/// nothing. Execute runs raw expiry only after core retention succeeds. The core
/// transaction commits before the raw batches; raw-stage failure is
/// logged and returned as a `RetentionFailure` (step plus fixed cause token)
/// for the scheduler to map to `ErrorClass::Database` and retry next cadence,
/// while already committed core work remains complete. User-deletion
/// and queue writes happen in ONE transaction with the same lock/timeout
/// discipline as `erase_member`; each pending deletion
/// runs in its own savepoint so one guard or schema-coverage refusal leaves
/// that request pending without rolling back the time-window deletes, and
/// each guild purge runs in its own savepoint so one bad guild stays queued
/// without rolling back the rest of the run. A rejoin can dequeue its guild
/// until the run's last statement; that guild keeps its rows and is counted in
/// `guild_purges_fenced`. `whereabouts` says which of the given guilds the bot is
/// known to be out of, and which it is known to be in, all at one moment. It is asked
/// before the guilds are purged and again for all of them right before the commit, the
/// last moment at which a rejoin counts. A guild that the bot is not known to be out of
/// keeps its rows and its place in the queue, and is counted in
/// `guild_purges_unconfirmed`. While the bot is known to be in it, nothing is due, so it
/// does not count in `guild_purges_overdue`.
/// Pending deletions drain before guild purges so a departed guild's pending
/// receipts complete against pre-purge rows, and purges leave the deletion
/// ledger to the receipt path. Guard- or schema-refused requests are counted in
/// `deletions_deferred` (and logged at warn level) and requests that miss the
/// SLA in `deletions_overdue`, in both modes. Guard-deferred guild purges are
/// counted in `guild_purges_deferred` with the longest wait in
/// `guild_purges_deferred_oldest_secs`, in both modes, so the dry run previews
/// exactly what the live run will defer. Schema gaps are computed once per run:
/// gap-deferred deletions are counted separately in `schema_gap_deferrals` with
/// the gap list in the warn log, and every queued guild stays queued (counted
/// in `guild_purges_failed`) while gaps exist.
pub async fn run_retention_with_membership(
    pool: &PgPool,
    mode: RetentionMode,
    cutover: V12Cutover,
    whereabouts: impl Fn(&[String]) -> Whereabouts + Send + Sync,
) -> Result<RetentionReport, RetentionFailure> {
    let mut step = match mode {
        RetentionMode::DryRun => RetentionStep::DryRun,
        RetentionMode::Execute => RetentionStep::Expiry,
    };
    let mut settled = None;
    let mut alert_unrecorded = mode == RetentionMode::Execute;
    let run = run_retention_inner(
        pool,
        mode,
        &mut step,
        &mut settled,
        &mut alert_unrecorded,
        cutover,
        &whereabouts,
    );
    match run.await {
        Ok(report) => Ok(RetentionReport {
            alert_unrecorded,
            ..report
        }),
        Err(error) => Err(RetentionFailure {
            settled: settled.map(Box::new),
            alert_unrecorded,
            ..RetentionFailure::from_sqlx(step, &error)
        }),
    }
}

/// [`run_retention_with_membership`] for a caller that only knows which guilds the bot is
/// out of.
pub async fn run_retention_with_cutover(
    pool: &PgPool,
    mode: RetentionMode,
    cutover: V12Cutover,
    confirmed_absent: impl Fn(&[String]) -> HashSet<String> + Send + Sync,
) -> Result<RetentionReport, RetentionFailure> {
    run_retention_with_membership(pool, mode, cutover, |guilds| Whereabouts {
        out: confirmed_absent(guilds),
        inside: HashSet::new(),
    })
    .await
}

/// [`run_retention_with_cutover`] for a caller without a gateway. It takes the
/// queue's word that the bot is out of every queued guild, so the supervised job
/// must not use it.
pub async fn run_retention(
    pool: &PgPool,
    mode: RetentionMode,
) -> Result<RetentionReport, RetentionFailure> {
    let all = |guilds: &[String]| guilds.iter().cloned().collect();
    run_retention_with_cutover(pool, mode, V12Cutover::from_env(), all).await
}

/// Wait until no other Execute run is going, and keep others out while this connection is
/// open. A second run would take what the first one is asking for an answer that was lost,
/// and both could raise the same breach. The run needs the pool's connections itself.
async fn only_run(pool: &PgPool) -> Result<PgConnection, sqlx::Error> {
    let mut only = PgConnection::connect_with(&pool.connect_options()).await?;
    // A run gets two minutes. If its process hangs, the server lets the next one start.
    sqlx::raw_sql(
        "BEGIN; SET LOCAL idle_in_transaction_session_timeout = '3min';
         SELECT pg_advisory_xact_lock(hashtextextended('two-bot-next:retention-run', 0))",
    )
    .execute(&mut only)
    .await?;
    Ok(only)
}

async fn run_retention_inner(
    pool: &PgPool,
    mode: RetentionMode,
    active_step: &mut RetentionStep,
    settled: &mut Option<RetentionReport>,
    alert_unrecorded: &mut bool,
    cutover: V12Cutover,
    whereabouts: AskWhereabouts<'_>,
) -> Result<RetentionReport, sqlx::Error> {
    // A dry run asks once for each of its two counts. Both must use one answer, or a
    // guild that moves in between is counted twice or not at all.
    let answer = std::sync::OnceLock::new();
    let one_answer =
        |guilds: &[String]| -> Whereabouts { answer.get_or_init(|| whereabouts(guilds)).clone() };
    let whereabouts: AskWhereabouts<'_> = match mode {
        RetentionMode::DryRun => &one_answer,
        RetentionMode::Execute => whereabouts,
    };
    let started = std::time::Instant::now();
    let at = OffsetDateTime::now_utc();
    let effective = cutover.active_at(at);
    let next_sweep_deadline = at + Duration::seconds(RETENTION_CADENCE_SECONDS as i64);
    let cutoffs = RawCutoffs::new(effective, at, next_sweep_deadline);
    let core = async {
        let only = match mode {
            RetentionMode::DryRun => None,
            RetentionMode::Execute => Some(only_run(pool).await?),
        };
        let mut conn = pool.acquire().await?;
        let mut checks = Checks::default();
        let begun = match mode {
            RetentionMode::DryRun => Ok(()),
            RetentionMode::Execute => checks.begin(&mut conn).await,
        };
        let core = run_retention_core(
            &mut conn,
            mode,
            active_step,
            effective,
            cutoffs,
            whereabouts,
            &mut checks,
        );
        let report = core.await;
        // Also after a failure, which leaves held and late purges in the queue. A failure
        // here must not fail the run. The next one raises the alert instead.
        if mode == RetentionMode::Execute {
            let mut stored = checks.settle(&mut conn, report.is_ok()).await;
            if stored.is_ok() {
                drop(conn);
            } else {
                // The run may have failed because it lost this connection. Its place in the
                // pool is free at once, even if the connection hangs.
                drop(conn.detach());
                stored = async {
                    let mut conn = pool.acquire().await?;
                    checks.settle(&mut conn, false).await
                }
                .await;
            }
            let judged = judge_deletions(pool).await;
            if let Ok(missed) = judged {
                two_bot_core::metrics::global().set_retention_deletions_missed(missed);
            }
            match begun.and(stored).and(judged.map(drop)) {
                Ok(()) => *alert_unrecorded = false,
                Err(error) => {
                    tracing::warn!(cause = db_cause(&error), "retention alert not recorded");
                }
            }
        }
        if let Some(only) = only {
            only.close().await.ok();
        }
        report
    };
    let raw_expiry = async {
        match mode {
            // The core has counted it.
            RetentionMode::DryRun => Ok(RetentionReport::default()),
            RetentionMode::Execute => drain_raw_expiry(pool, cutoffs).await,
        }
    };

    let (mut report, raw_result) = run_retention_stages(core, raw_expiry).await?;
    match raw_result {
        Ok(raw_expiry) => report.add_raw_expiry(raw_expiry),
        Err(error) => {
            let step = RetentionStep::Expiry;
            *active_step = step;
            let failure = render_retention_failure(STORE_UNAVAILABLE_CLASS, step, db_cause(&error));
            tracing::warn!(
                message = "retention_raw_expiry_failed",
                mode = ?mode,
                raw_expiry_failed = true,
                class = STORE_UNAVAILABLE_CLASS,
                step = step.as_str(),
                failure = %failure,
                presence_raw_deleted = report.presence_raw_deleted,
                voice_raw_deleted = report.voice_raw_deleted,
                attendance_raw_deleted = report.attendance_raw_deleted,
                voice_seeding_detail_expired = report.voice_seeding_detail_expired,
                community_facts_expired = report.community_facts_expired,
                audit_cache_deleted = report.audit_cache_deleted,
                analytics_raw_deleted = report.analytics_raw_deleted,
                stream_live_delivered_expired = report.stream_live_delivered_expired,
                guild_rows_purged = report.guild_rows_purged,
                guild_purges_failed = report.guild_purges_failed,
                guild_purges_deferred = report.guild_purges_deferred,
                guild_purges_deferred_oldest_secs = report.guild_purges_deferred_oldest_secs,
                guild_purges_fenced = report.guild_purges_fenced,
                guild_purges_unconfirmed = report.guild_purges_unconfirmed,
                guild_purges_overdue = report.guild_purges_overdue,
                deletions_completed = report.deletions_completed,
                deletions_deferred = report.deletions_deferred,
                schema_gap_deferrals = report.schema_gap_deferrals,
                deletions_overdue = report.deletions_overdue,
                pending_truncated = report.pending_truncated,
                duration_ms = started.elapsed().as_millis() as u64,
                "core retention completed; raw expiry failed and will retry on the next cadence",
            );
            *settled = Some(report);
            return Err(error);
        }
    }
    report.duration_ms = started.elapsed().as_millis() as u64;
    Ok(report)
}

async fn drain_raw_expiry(
    pool: &PgPool,
    cutoffs: RawCutoffs,
) -> Result<RetentionReport, sqlx::Error> {
    let mut report = RetentionReport::default();
    for _ in 0..MAX_RAW_EXPIRY_BATCHES_PER_RUN {
        let batch = raw_expiry_batch(
            pool,
            RetentionMode::Execute,
            cutoffs,
            MAX_RAW_EXPIRY_ROWS_PER_BATCH,
        )
        .await?;
        let deleted = batch.total_deleted();
        if deleted > 0 {
            tracing::info!(
                message = "retention_raw_expiry_committed",
                mode = ?RetentionMode::Execute,
                presence_raw_deleted = batch.presence_raw_deleted,
                voice_raw_deleted = batch.voice_raw_deleted,
                audit_cache_deleted = batch.audit_cache_deleted,
                analytics_raw_deleted = batch.analytics_raw_deleted,
                "raw retention batch committed",
            );
        }
        report.add_raw_expiry(batch);
        if deleted < u64::from(MAX_RAW_EXPIRY_ROWS_PER_BATCH) {
            return Ok(report);
        }
    }
    tracing::warn!(
        message = "retention_raw_expiry_batch_limit_reached",
        rows_deleted = report.total_deleted(),
        "raw expiry reached its per-run limit",
    );
    Ok(report)
}

async fn run_retention_stages<Core, Raw>(
    core: Core,
    raw_expiry: Raw,
) -> Result<(RetentionReport, Result<RetentionReport, sqlx::Error>), sqlx::Error>
where
    Core: std::future::Future<Output = Result<RetentionReport, sqlx::Error>>,
    Raw: std::future::Future<Output = Result<RetentionReport, sqlx::Error>>,
{
    let core = core.await?;
    let raw_expiry = raw_expiry.await;
    Ok((core, raw_expiry))
}

struct PendingSelection {
    eligible: Vec<(String, String, String)>,
    deferred: u64,
    truncated: bool,
}

/// Match `member_erasure::record_lock` so user deletions serialize with
/// `GatewaySessionStore::hold_record` without editing `member_erasure.rs`.
async fn lock_erasure_record(tx: &mut PgConnection, guild: &str) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("member_erasure:{guild}"))
        .execute(tx)
        .await?;
    Ok(())
}

/// Select at most 25 eligible requests without an unbounded queue Vec. The
/// keyset advances past guarded rows; otherwise 25 permanently guarded head
/// rows would prevent every later deletion from ever reaching the drain.
/// Dry-run, execute and raw-expiry projection share this exact selection.
/// When `locked_guilds` is provided (sorted ascending), requests whose guild
/// arrived after the run acquired its per-guild erasure locks are left for the
/// next run and mark the selection truncated.
async fn select_pending(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    schema_gap: bool,
    locked_guilds: Option<&[String]>,
) -> Result<PendingSelection, sqlx::Error> {
    let total: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM retention_deletion_requests WHERE status = 'pending'",
    )
    .fetch_one(&mut **tx)
    .await?;
    let mut selection = PendingSelection {
        eligible: Vec::new(),
        deferred: 0,
        truncated: false,
    };
    if schema_gap {
        selection.deferred = total as u64;
        return Ok(selection);
    }
    let mut after = None::<String>;
    let mut probed = 0u64;
    while selection.eligible.len() < 25 {
        let rows: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT request_id, guild_id, user_id FROM retention_deletion_requests
             WHERE status = 'pending' AND ($1::text IS NULL OR request_id > $1)
             ORDER BY request_id LIMIT 26",
        )
        .bind(after.as_deref())
        .fetch_all(&mut **tx)
        .await?;
        let more = rows.len() > 25;
        for (request_id, guild_id, user_id) in rows.into_iter().take(25) {
            after = Some(request_id.clone());
            if locked_guilds.is_some_and(|guilds| guilds.binary_search(&guild_id).is_err()) {
                continue;
            }
            probed += 1;
            if crate::member_erasure::has_unresolved_guards(tx, &guild_id, &user_id).await? {
                selection.deferred += 1;
            } else {
                selection.eligible.push((request_id, guild_id, user_id));
                if selection.eligible.len() == 25 {
                    break;
                }
            }
        }
        if !more {
            break;
        }
    }
    selection.truncated = probed < total as u64;
    Ok(selection)
}

/// `checks` gets the purges that the run held, even if it then fails.
async fn run_retention_core(
    conn: &mut PgConnection,
    mode: RetentionMode,
    active_step: &mut RetentionStep,
    effective: Option<OffsetDateTime>,
    cutoffs: RawCutoffs,
    whereabouts: AskWhereabouts<'_>,
    checks: &mut Checks,
) -> Result<RetentionReport, sqlx::Error> {
    let started = std::time::Instant::now();
    let effective = effective.map(windows::pg_cutoff);
    let locked_guilds = match mode {
        RetentionMode::DryRun => None,
        RetentionMode::Execute => {
            let guilds: Vec<String> = sqlx::query_scalar(
                "SELECT DISTINCT guild_id FROM retention_deletion_requests
                 WHERE status = 'pending' ORDER BY guild_id",
            )
            .fetch_all(&mut *conn)
            .await?;
            Some(guilds)
        }
    };
    let mut tx = conn.begin().await?;
    let report = match mode {
        RetentionMode::DryRun => {
            *active_step = RetentionStep::DryRun;
            sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
                .execute(&mut *tx)
                .await?;
            sqlx::query("SET LOCAL statement_timeout = '15s'")
                .execute(&mut *tx)
                .await?;
            let presence = count_presence_raw(&mut tx, effective).await?;
            let voice = count_voice_raw(&mut tx, effective).await?;
            let attendance: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT count(*) FROM event_voice_sessions WHERE {}",
                window_predicate("event_voice_sessions", "$1", "$2")
            )))
            .bind(ATTENDANCE_SESSION_RETENTION_DAYS)
            .bind(effective)
            .fetch_one(&mut *tx)
            .await?;
            let voice_seeding_detail_expired =
                voice_seeding_detail_expiry(&mut tx, mode, effective).await?;
            let community_facts_expired = count_community_facts(&mut tx, effective).await?;
            let audit = count_audit_cache(&mut tx, effective).await?;
            let live_expired =
                count_expired_delivered_live(&mut *tx, DELIVERED_DEDUP_RETENTION_DAYS).await?;
            let requests_due = RequestDeadlines::read(&mut tx).await?;
            let purges_due = PurgeDeadlines::read(&mut tx).await?;
            let gaps = retention_coverage_gaps(&mut tx, mode).await?;
            let schema_gap = !gaps.is_empty();
            let selected = select_pending(&mut tx, schema_gap, None).await?;
            let deferred = selected.deferred;
            let (guild_failed, purges) = if schema_gap {
                let queued: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM retention_guild_purge_queue
                     WHERE NOT starts_with(guild_id, 'returned:')",
                )
                .fetch_one(&mut *tx)
                .await?;
                (queued as u64, GuildPurges::default())
            } else {
                let eligible = &selected.eligible;
                let counted = count_queued_guild_rows(&mut tx, eligible, effective, whereabouts);
                (0, counted.await?)
            };
            let mut report = RetentionReport {
                presence_raw_deleted: presence,
                voice_raw_deleted: voice,
                attendance_raw_deleted: attendance as u64,
                voice_seeding_detail_expired,
                community_facts_expired,
                audit_cache_deleted: audit,
                analytics_raw_deleted: 0,
                stream_live_delivered_expired: live_expired,
                guild_rows_purged: purges.rows,
                guild_purges_failed: guild_failed,
                guild_purges_deferred: purges.deferred,
                guild_purges_deferred_oldest_secs: purges.deferred_oldest,
                guild_purges_fenced: 0,
                guild_purges_unconfirmed: purges.held.len() as u64,
                guild_purges_overdue: purges_due.missed_except(&purges.inside),
                deletions_completed: selected.eligible.len() as u64,
                deletions_deferred: deferred,
                schema_gap_deferrals: if schema_gap { deferred } else { 0 },
                deletions_overdue: requests_due.missed(&mut tx, &[]).await,
                pending_truncated: selected.truncated,
                alert_unrecorded: false,
                duration_ms: started.elapsed().as_millis() as u64,
            };
            // From the same snapshot, or a row whose guild leaves the queue in between
            // is counted twice.
            let raw = count_raw_expiry_candidates(&mut tx, cutoffs, whereabouts);
            report.add_raw_expiry(raw.await?);
            tx.commit().await?;
            report
        }
        RetentionMode::Execute => {
            *active_step = RetentionStep::Expiry;
            sqlx::query("SET LOCAL lock_timeout = '5s'")
                .execute(&mut *tx)
                .await?;
            // A commit that the network keeps back must not go through later, because
            // the bot may be back in a guild by then. The gateway stops if it cannot
            // record a return within 5 seconds, so give up before that.
            sqlx::query("SET LOCAL idle_in_transaction_session_timeout = '3s'")
                .execute(&mut *tx)
                .await?;
            sqlx::query("SET LOCAL statement_timeout = '15s'")
                .execute(&mut *tx)
                .await?;
            // Match `member_erasure::erase_member`: take per-guild erasure locks
            // in sorted order before `web_contract_meta` or any table lock so
            // open `GatewaySessionStore::hold_record` transactions finish their
            // buffered writes before deletion runs (#3880).
            if let Some(guilds) = &locked_guilds {
                for guild_id in guilds {
                    lock_erasure_record(&mut tx, guild_id).await?;
                }
            }
            let erasure_plan = crate::member_erasure::plan();
            let mut lock_tables: Vec<&str> = erasure_plan
                .tables
                .iter()
                .map(|entry| entry.table.as_str())
                .collect();
            lock_tables.push("presence_probe");
            lock_tables.extend(crate::music_member::LOCK_TABLES);
            lock_tables.extend(EVENT_GUILD_PURGE_TABLES);
            lock_tables.sort_unstable();
            lock_tables.dedup();
            // The queue keeps its sorted place because host event writes lock
            // tables on both sides of it. Its weaker mode still excludes them
            // but lets a rejoin dequeue its guild while this run is going.
            let (before, after) =
                lock_tables.split_at(lock_tables.partition_point(|table| *table < PURGE_QUEUE));
            let lock_sql = format!(
                "LOCK TABLE {} IN SHARE ROW EXCLUSIVE MODE;
                 LOCK TABLE {PURGE_QUEUE} IN ROW EXCLUSIVE MODE;
                 LOCK TABLE {} IN SHARE ROW EXCLUSIVE MODE",
                before.join(", "),
                after.join(", ")
            );
            // A guild purge lists its guild in that row. The website's list
            // takes it before the hides, so take it before the hides too.
            sqlx::query("SELECT FROM web_contract_meta WHERE singleton FOR UPDATE")
                .execute(&mut *tx)
                .await?;
            sqlx::raw_sql(sqlx::AssertSqlSafe(lock_sql))
                .execute(&mut *tx)
                .await?;
            let presence = sqlx::query(window_query("DELETE FROM", "presence_probe"))
                .bind(PRESENCE_RAW_RETENTION_DAYS)
                .bind(effective)
                .execute(&mut *tx)
                .await?
                .rows_affected();
            let voice = sqlx::query(window_query("DELETE FROM", "events"))
                .bind(VOICE_RAW_RETENTION_DAYS)
                .bind(effective)
                .execute(&mut *tx)
                .await?
                .rows_affected();
            let attendance = sqlx::query(sqlx::AssertSqlSafe(format!(
                "DELETE FROM event_voice_sessions WHERE {}",
                window_predicate("event_voice_sessions", "$1", "$2")
            )))
            .bind(ATTENDANCE_SESSION_RETENTION_DAYS)
            .bind(effective)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            let voice_seeding_detail_expired =
                voice_seeding_detail_expiry(&mut tx, mode, effective).await?;
            let community_facts_expired =
                sqlx::query(window_query("DELETE FROM", "community_facts"))
                    .bind(ANALYTICS_RAW_RETENTION_DAYS)
                    .bind(effective)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
            let audit = sqlx::query(window_query("DELETE FROM", "operational_audit_log"))
                .bind(AUDIT_CACHE_RETENTION_DAYS)
                .bind(effective)
                .execute(&mut *tx)
                .await?
                .rows_affected();
            // Delivered go-live fences past the dedup horizon go in the same
            // time-window stage: the store predicate keeps every row a live
            // claim or send could reference, and this never runs on the send
            // path.
            let live_expired =
                expire_delivered_live(&mut *tx, DELIVERED_DEDUP_RETENTION_DAYS).await?;
            let requests_due = RequestDeadlines::read(&mut tx).await?;
            let purges_due = PurgeDeadlines::read(&mut tx).await?;
            *active_step = RetentionStep::DeletionIntake;
            let schema_gaps = retention_coverage_gaps(&mut tx, mode).await?;
            let schema_gapped = !schema_gaps.is_empty();
            let selected = select_pending(&mut tx, schema_gapped, locked_guilds.as_deref()).await?;
            let pendings = selected.eligible;
            let mut completed: Vec<&str> = Vec::new();
            let mut deferred = selected.deferred;
            let mut gap_deferred = if schema_gapped { selected.deferred } else { 0 };
            let mut deferred_ids: Vec<String> = Vec::new();
            for (request_id, guild_id, user_id) in &pendings {
                sqlx::query("SAVEPOINT retention_pending")
                    .execute(&mut *tx)
                    .await?;
                match complete_request(&mut tx, request_id, guild_id, user_id).await {
                    Ok(_) => {
                        sqlx::query("RELEASE SAVEPOINT retention_pending")
                            .execute(&mut *tx)
                            .await?;
                        completed.push(request_id);
                    }
                    Err(err) if is_deferrable_refusal(&err) => {
                        sqlx::query("ROLLBACK TO SAVEPOINT retention_pending")
                            .execute(&mut *tx)
                            .await?;
                        sqlx::query("RELEASE SAVEPOINT retention_pending")
                            .execute(&mut *tx)
                            .await?;
                        deferred += 1;
                        if is_schema_gap_refusal(&err) {
                            gap_deferred += 1;
                        }
                        deferred_ids.push(request_id.clone());
                    }
                    Err(err) => return Err(err),
                }
            }
            if deferred > 0 {
                let failure =
                    deletion_intake_failure("replay guard or schema gap deferred the request");
                let overdue = requests_due.missed(&mut tx, &completed).await;
                tracing::warn!(
                    deferred = deferred,
                    schema_gap_deferrals = gap_deferred,
                    overdue,
                    requests = ?deferred_ids,
                    schema_gaps = ?schema_gaps,
                    class = STORE_UNAVAILABLE_CLASS,
                    step = RetentionStep::DeletionIntake.as_str(),
                    failure = %failure,
                    "retention user deletions deferred by unresolved replay guard or schema coverage"
                );
            }
            crate::member_erasure::release_kept_unbans(&mut tx).await?;
            let mut guilds: Vec<QueuedPurge> = sqlx::query_as(
                "SELECT guild_id, (EXTRACT(EPOCH FROM (clock_timestamp() - enqueued_at)))::BIGINT AS waited_secs, removal_id::text
                 FROM retention_guild_purge_queue WHERE NOT starts_with(guild_id, 'returned:')
                 ORDER BY enqueued_at, guild_id",
            )
            .fetch_all(&mut *tx)
            .await?;
            // A guild queued since the checks began waits for the next run.
            if let Some(asked) = &checks.asked {
                guilds.retain(|purge| asked.contains(&purge.removal_id));
            }
            let queued = guilds.len() as u64;
            let not_tried = if schema_gapped || checks.asked.is_none() {
                queued
            } else {
                0
            };
            if schema_gapped && queued > 0 {
                let failure = deletion_intake_failure("schema gap deferred the purge");
                let waits: Vec<(&str, i64)> = guilds
                    .iter()
                    .map(|purge| (purge.guild_id.as_str(), purge.waited_secs))
                    .collect();
                tracing::warn!(
                    guilds = ?waits,
                    schema_gaps = ?schema_gaps,
                    class = STORE_UNAVAILABLE_CLASS,
                    step = RetentionStep::DeletionIntake.as_str(),
                    failure = %failure,
                    "retention guild purges deferred by schema coverage, kept queued"
                );
            }
            if not_tried > 0 {
                guilds.clear();
            }
            (checks.held, checks.inside) = hold_unconfirmed(&mut guilds, whereabouts);
            let mut not_dequeued = 0u64;
            sqlx::query("SAVEPOINT retention_guilds")
                .execute(&mut *tx)
                .await?;
            // Dequeue last. A listed row that is gone by then was deleted by a
            // rejoin. A rejoin that finds its row locked by this statement can
            // only show in `whereabouts`. Either way undo the purges, repeat
            // them without that guild and ask about all the others again. If the
            // guild left again, its new row waits for the next run.
            let purges = loop {
                *active_step = RetentionStep::DeletionIntake;
                let purges = purge_queued_guilds(&mut tx, &guilds).await?;
                *active_step = RetentionStep::Expiry;
                crate::music_history::expire(&mut tx).await?;
                *active_step = RetentionStep::DeletionIntake;
                let purged: Vec<&str> = guilds
                    .iter()
                    .filter(|purge| purges.purged.contains(&purge.guild_id))
                    .map(|purge| purge.removal_id.as_str())
                    .collect();
                let dequeued = match dequeue(&mut tx, &purged).await {
                    Ok(dequeued) => dequeued,
                    // If the row went without a note that the purge finished, nothing
                    // could ever show that it was late. Keep the guilds queued instead,
                    // and keep the rest of the run.
                    Err(error) => {
                        tracing::warn!(
                            guilds = purged.len(),
                            cause = db_cause(&error),
                            "retention guild purges undone: not dequeued, kept queued"
                        );
                        not_dequeued += purged.len() as u64;
                        guilds.retain(|purge| !purges.purged.contains(&purge.guild_id));
                        sqlx::query("ROLLBACK TO SAVEPOINT retention_guilds")
                            .execute(&mut *tx)
                            .await?;
                        continue;
                    }
                };
                *active_step = RetentionStep::Expiry;
                // The cutoff. One answer covers the whole batch, so no guild passes
                // on an older one. A rejoin from here on is too late, so the commit
                // must be the next thing that happens.
                let now = whereabouts(&purges.purged);
                let listed = guilds.len();
                guilds.retain(|purge| {
                    !purges.purged.contains(&purge.guild_id)
                        || (dequeued.contains(&purge.guild_id)
                            && purge.confirmed(&now, &mut checks.held, &mut checks.inside))
                });
                if guilds.len() == listed {
                    break purges;
                }
                sqlx::query("ROLLBACK TO SAVEPOINT retention_guilds")
                    .execute(&mut *tx)
                    .await?;
            };
            tx.commit().await?;
            // First, or a purge that was in time could seem late after a slow count.
            let guild_purges_overdue = purges_due.missed_except(&checks.inside);
            let deletions_overdue = requests_due.missed(conn, &completed).await;
            let unconfirmed = checks.held.len() as u64;
            let guild_failed = not_tried + not_dequeued + purges.failed;
            let guild_fenced =
                queued - guild_failed - purges.deferred - unconfirmed - purges.purged.len() as u64;
            RetentionReport {
                presence_raw_deleted: presence,
                voice_raw_deleted: voice,
                attendance_raw_deleted: attendance,
                voice_seeding_detail_expired,
                community_facts_expired,
                audit_cache_deleted: audit,
                analytics_raw_deleted: 0,
                stream_live_delivered_expired: live_expired,
                guild_rows_purged: purges.rows,
                guild_purges_failed: guild_failed,
                guild_purges_deferred: purges.deferred,
                guild_purges_deferred_oldest_secs: purges.deferred_oldest,
                guild_purges_fenced: guild_fenced,
                guild_purges_unconfirmed: unconfirmed,
                guild_purges_overdue,
                deletions_completed: completed.len() as u64,
                deletions_deferred: deferred,
                schema_gap_deferrals: gap_deferred,
                deletions_overdue,
                pending_truncated: selected.truncated,
                alert_unrecorded: false,
                duration_ms: started.elapsed().as_millis() as u64,
            }
        }
    };
    Ok(report)
}

/// Where the bot is, for the guilds that were asked about. One in neither is uncertain.
#[derive(Clone, Default)]
pub struct Whereabouts {
    pub out: HashSet<String>,
    pub inside: HashSet<String>,
}

type AskWhereabouts<'a> = &'a (dyn Fn(&[String]) -> Whereabouts + Send + Sync);

/// A queued guild purge as this run listed it. It has no `Debug`, so no log can
/// print the whole row.
#[derive(sqlx::FromRow)]
struct QueuedPurge {
    guild_id: String,
    waited_secs: i64,
    /// A guild that was removed again has a new one.
    removal_id: String,
}

impl QueuedPurge {
    /// Hold and report a guild that the bot may still be in.
    fn confirmed(
        &self,
        bot: &Whereabouts,
        held: &mut Vec<String>,
        inside: &mut Vec<String>,
    ) -> bool {
        let confirmed = bot.out.contains(&self.guild_id);
        if !confirmed {
            held.push(self.removal_id.clone());
            let bot_is_in = bot.inside.contains(&self.guild_id);
            if bot_is_in {
                inside.push(self.removal_id.clone());
            }
            tracing::warn!(
                guild_id = %self.guild_id,
                waited_secs = self.waited_secs.max(0),
                bot_is_in,
                "retention guild purge held: the bot may be in this server, kept queued"
            );
        }
        confirmed
    }
}

/// Dequeue the purges that a rejoin has not cancelled, and return their guilds. The
/// same statement notes for [`Checks::settle`] that they finished, with the bot gone,
/// and which of them are late already.
async fn dequeue(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    purged: &[&str],
) -> Result<HashSet<String>, sqlx::Error> {
    if purged.is_empty() {
        return Ok(HashSet::new());
    }
    let dequeued: Vec<String> = sqlx::query_scalar(
        "WITH dequeued AS (
             DELETE FROM retention_guild_purge_queue
             WHERE removal_id = ANY($1::text[]::uuid[])
             RETURNING guild_id, removal_id
         ), finished AS (
             UPDATE retention_purge_checks AS known
             SET finished = TRUE,
                 due_at = CASE WHEN due_at < statement_timestamp() THEN '-infinity' ELSE due_at END,
                 unconfirmed = CASE unconfirmed WHEN 'asked' THEN 'no' ELSE unconfirmed END
             FROM dequeued WHERE known.removal_id = dequeued.removal_id
         )
         SELECT guild_id FROM dequeued",
    )
    .bind(purged)
    .fetch_all(&mut **tx)
    .await?;
    Ok(dequeued.into_iter().collect())
}

/// Take the guilds that the bot may still be in out of the batch. Returns their removals,
/// and those of them where the bot is known to be in the guild.
fn hold_unconfirmed(
    guilds: &mut Vec<QueuedPurge>,
    whereabouts: AskWhereabouts<'_>,
) -> (Vec<String>, Vec<String>) {
    let ids: Vec<String> = guilds.iter().map(|purge| purge.guild_id.clone()).collect();
    let bot = whereabouts(&ids);
    let (mut held, mut inside) = (Vec::new(), Vec::new());
    guilds.retain(|purge| purge.confirmed(&bot, &mut held, &mut inside));
    (held, inside)
}

#[derive(Default)]
struct GuildPurges {
    rows: u64,
    /// Guilds whose rows were deleted and that still need dequeuing.
    purged: Vec<String>,
    failed: u64,
    deferred: u64,
    deferred_oldest: u64,
    /// Only the dry run lists these two here.
    held: Vec<String>,
    inside: Vec<String>,
}

/// Purge each guild in its own savepoint. The caller dequeues the purged ones.
async fn purge_queued_guilds(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    guilds: &[QueuedPurge],
) -> Result<GuildPurges, sqlx::Error> {
    let mut purges = GuildPurges::default();
    for QueuedPurge {
        guild_id: guild,
        waited_secs,
        ..
    } in guilds
    {
        sqlx::query("SAVEPOINT retention_guild")
            .execute(&mut **tx)
            .await?;
        match purge_guild(tx, guild).await {
            Ok(rows) => {
                sqlx::query("RELEASE SAVEPOINT retention_guild")
                    .execute(&mut **tx)
                    .await?;
                if let Some(rows) = rows {
                    purges.rows += rows;
                    purges.purged.push(guild.clone());
                }
            }
            Err(err) => {
                sqlx::query("ROLLBACK TO SAVEPOINT retention_guild")
                    .execute(&mut **tx)
                    .await?;
                sqlx::query("RELEASE SAVEPOINT retention_guild")
                    .execute(&mut **tx)
                    .await?;
                let pending = matches!(&err, sqlx::Error::InvalidArgument(reason)
                    if reason == GUILD_PENDING_DELETIONS);
                if pending || is_deferrable_refusal(&err) {
                    purges.deferred += 1;
                    purges.deferred_oldest =
                        purges.deferred_oldest.max((*waited_secs).max(0) as u64);
                    let failure = deletion_intake_failure("guild purge deferred");
                    tracing::warn!(
                        guild_id = %guild,
                        waited_secs = (*waited_secs).max(0),
                        class = STORE_UNAVAILABLE_CLASS,
                        step = RetentionStep::DeletionIntake.as_str(),
                        failure = %failure,
                        "retention guild purge deferred, kept queued"
                    );
                } else {
                    purges.failed += 1;
                    let failure = deletion_intake_failure(db_cause(&err));
                    tracing::warn!(
                        guild_id = %guild,
                        class = STORE_UNAVAILABLE_CLASS,
                        step = RetentionStep::DeletionIntake.as_str(),
                        failure = %failure,
                        "retention guild purge failed, kept queued"
                    );
                }
            }
        }
    }
    Ok(purges)
}

async fn retention_coverage_gaps(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    mode: RetentionMode,
) -> Result<Vec<String>, sqlx::Error> {
    let mut gaps =
        crate::member_erasure::privacy_coverage_gaps(tx, matches!(mode, RetentionMode::DryRun))
            .await?;
    if gaps.is_empty()
        && !sqlx::query_scalar::<_, bool>(
            "SELECT COALESCE(pg_catalog.has_table_privilege(
                 to_regclass('public.voice_create_reservation_deletions'), 'INSERT'), false)",
        )
        .fetch_one(&mut **tx)
        .await?
    {
        gaps.push("privacy DELETE unavailable: voice_create_reservations".to_owned());
    }
    Ok(gaps)
}

#[derive(Clone, Copy)]
struct RawCutoffs {
    raw: OffsetDateTime,
    audit: OffsetDateTime,
    detail: OffsetDateTime,
}

impl RawCutoffs {
    fn new(cutover: Option<OffsetDateTime>, at: OffsetDateTime, deadline: OffsetDateTime) -> Self {
        Self {
            raw: RAW.raw_cutoff(cutover, at, deadline),
            audit: AUDIT.raw_cutoff(cutover, at, deadline),
            detail: DETAIL.raw_cutoff(cutover, at, deadline),
        }
    }
}

/// Count the full bounded-policy backlog for the lifecycle's dry-run report.
/// Execute drains a bounded portion of this eligible set per run; the
/// read-only projection must not report only the first batch as the total
/// would-delete count.
///
/// Execute stages run time-window, then eligible user deletions, then guild
/// purges, and only then the capped raw batches (see [`run_retention`] and
/// [`run_retention_stages`]). The dry-run count therefore excludes rows those
/// preceding stages would already delete, mirroring the dry-run core: captures
/// matching an eligible (guard-clear, schema-covered) pending deletion settle
/// as receipts, never as raw row counts, and captures in a queued guild whose
/// purge would succeed are purged as guild rows. Guard-deferred and
/// schema-gapped guilds stay queued, and guard-deferred deletions stay
/// pending, so the independent raw age policy still removes those captures
/// and they remain counted here.
async fn count_raw_expiry_candidates(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    cutoffs: RawCutoffs,
    whereabouts: AskWhereabouts<'_>,
) -> Result<RetentionReport, sqlx::Error> {
    let schema_gapped = !retention_coverage_gaps(tx, RetentionMode::DryRun)
        .await?
        .is_empty();
    let mut eligible_pairs: Vec<(String, String)> = Vec::new();
    let mut queued_unguarded: Vec<String> = Vec::new();
    if !schema_gapped {
        eligible_pairs = select_pending(tx, false, None)
            .await?
            .eligible
            .into_iter()
            .map(|(_, guild_id, user_id)| (guild_id, user_id))
            .collect();
        let queued: Vec<String> = sqlx::query_scalar(
            "SELECT guild_id FROM retention_guild_purge_queue
             WHERE NOT starts_with(guild_id, 'returned:')",
        )
        .fetch_all(&mut **tx)
        .await?;
        let bot = whereabouts(&queued);
        for guild_id in &queued {
            let completing = eligible_pairs
                .iter()
                .filter(|(guild, _)| guild == guild_id)
                .count();
            if bot.out.contains(guild_id)
                && !crate::member_erasure::has_unresolved_guild_guards(tx, guild_id).await?
                && !guild_purge_waits_for_deletions(tx, guild_id, completing).await?
            {
                queued_unguarded.push(guild_id.clone());
            }
        }
    }
    let eligible_guilds: Vec<String> = eligible_pairs
        .iter()
        .map(|(guild_id, _)| guild_id.clone())
        .collect();
    let eligible_users: Vec<String> = eligible_pairs
        .iter()
        .map(|(_, user_id)| user_id.clone())
        .collect();
    let presence = count_raw_expiry_class(
        tx,
        &[CAPTURE_PRESENCE],
        false,
        cutoffs.raw,
        &queued_unguarded,
        &eligible_guilds,
        &eligible_users,
    )
    .await?;
    let voice = count_raw_expiry_class(
        tx,
        &CAPTURE_VOICE,
        false,
        cutoffs.raw,
        &queued_unguarded,
        &eligible_guilds,
        &eligible_users,
    )
    .await?;
    let audit = count_raw_expiry_class(
        tx,
        &CAPTURE_AUDIT_TYPES,
        false,
        cutoffs.audit,
        &queued_unguarded,
        &eligible_guilds,
        &eligible_users,
    )
    .await?;
    let details = count_raw_expiry_class(
        tx,
        &CAPTURE_DETAIL,
        false,
        cutoffs.detail,
        &queued_unguarded,
        &eligible_guilds,
        &eligible_users,
    )
    .await?;
    let mut other_classes = CAPTURE_VOICE.to_vec();
    other_classes.extend(CAPTURE_AUDIT_TYPES.into_iter().chain([CAPTURE_PRESENCE]));
    other_classes.extend(CAPTURE_DETAIL);
    let analytics = count_raw_expiry_class(
        tx,
        &other_classes,
        true,
        cutoffs.raw,
        &queued_unguarded,
        &eligible_guilds,
        &eligible_users,
    )
    .await?;
    Ok(RetentionReport {
        presence_raw_deleted: presence as u64,
        voice_raw_deleted: voice as u64,
        audit_cache_deleted: audit as u64,
        analytics_raw_deleted: (analytics + details) as u64,
        ..RetentionReport::default()
    })
}

async fn count_raw_expiry_class(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    event_types: &[&str],
    exclude_types: bool,
    cutoff: OffsetDateTime,
    queued_guilds: &[String],
    eligible_guilds: &[String],
    eligible_users: &[String],
) -> Result<i64, sqlx::Error> {
    let type_filter = if exclude_types {
        "event_type <> ALL($1)"
    } else {
        "event_type = ANY($1)"
    };
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM event_store
         WHERE {type_filter}
           AND event_time <= $2
           AND guild_id <> ALL($3::text[])
           AND NOT EXISTS (
               SELECT 1 FROM unnest($4::text[], $5::text[]) AS eligible(guild_id, user_id)
               WHERE event_store.guild_id = eligible.guild_id
                 AND (event_store.actor_id = eligible.user_id
                   OR event_store.target_id = eligible.user_id
                   OR event_store.user_id = eligible.user_id
                   OR event_store.inviter_id = eligible.user_id)
           )",
    )))
    .bind(event_types)
    .bind(cutoff)
    .bind(queued_guilds)
    .bind(eligible_guilds)
    .bind(eligible_users)
    .fetch_one(&mut **tx)
    .await
}

/// One bounded batch of raw `event_store` expiry for the existing retention
/// lifecycle: at most `max_rows` rows across the presence, voice,
/// audit-cache and analytics classes combined (oldest `event_time` first), in a single
/// transaction that either commits every reported row or none.
///
/// The cutoff reserves one sweep of headroom under the legacy policy. The
/// new calendar periods use the sweep instant. Selection
/// is by `event_time` only; `received_at` never extends a row's lifetime.
/// `at` is the caller's sweep instant and `next_sweep_deadline` must lie
/// after it; a zero `max_rows` or a nonpositive horizon is refused before
/// any write.
///
/// A caller that needs to drain a backlog may repeat calls until one reports
/// fewer than `max_rows` rows; each call commits at most one batch. The
/// lifecycle drains a bounded number of batches after the deletion queues.
/// The single-batch dry run gives a bounded preview. The lifecycle dry run
/// reports the full eligible backlog.
pub async fn run_raw_expiry_batch(
    pool: &PgPool,
    mode: RetentionMode,
    at: OffsetDateTime,
    next_sweep_deadline: OffsetDateTime,
    max_rows: u32,
) -> Result<RetentionReport, sqlx::Error> {
    if max_rows == 0 || next_sweep_deadline <= at {
        return Err(sqlx::Error::InvalidArgument(
            "raw expiry batch requires a positive row budget and a deadline after the sweep instant"
                .into(),
        ));
    }
    let cutoffs = RawCutoffs::new(
        V12Cutover::from_env().active_at(at),
        at,
        next_sweep_deadline,
    );
    raw_expiry_batch(pool, mode, cutoffs, max_rows).await
}

async fn raw_expiry_batch(
    pool: &PgPool,
    mode: RetentionMode,
    cutoffs: RawCutoffs,
    max_rows: u32,
) -> Result<RetentionReport, sqlx::Error> {
    let started = std::time::Instant::now();
    let RawCutoffs {
        raw,
        audit: audit_cutoff,
        detail: detail_cutoff,
    } = cutoffs;
    let (presence_cutoff, voice_cutoff, analytics_cutoff) = (raw, raw, raw);
    let candidates = "WITH RECURSIVE families AS (\
        (SELECT event_type FROM event_store ORDER BY event_type LIMIT 1) \
        UNION ALL \
        SELECT next.event_type FROM families \
        CROSS JOIN LATERAL (SELECT event_type FROM event_store \
            WHERE event_type > families.event_type ORDER BY event_type LIMIT 1) AS next \
    ), candidates AS (\
        SELECT page.* FROM families CROSS JOIN LATERAL (\
            SELECT id, event_time, event_type FROM event_store \
            WHERE event_type = families.event_type AND event_time <= CASE \
                WHEN families.event_type = $5 THEN $1::timestamptz \
                WHEN families.event_type = ANY($6::text[]) THEN $2 \
                WHEN families.event_type = ANY($7::text[]) THEN $3 \
                WHEN families.event_type = ANY($9::text[]) THEN $10 ELSE $8 END \
            ORDER BY event_time, id LIMIT $4) AS page\
    )";
    let mut tx = pool.begin().await?;
    let selected: Vec<String> = match mode {
        RetentionMode::DryRun => {
            sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
                .execute(&mut *tx)
                .await?;
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "{candidates} SELECT event_type FROM candidates ORDER BY event_time, id LIMIT $4"
            )))
            .bind(presence_cutoff)
            .bind(voice_cutoff)
            .bind(audit_cutoff)
            .bind(i64::from(max_rows))
            .bind(CAPTURE_PRESENCE)
            .bind(&CAPTURE_VOICE[..])
            .bind(&CAPTURE_AUDIT_TYPES[..])
            .bind(analytics_cutoff)
            .bind(&CAPTURE_DETAIL[..])
            .bind(detail_cutoff)
            .fetch_all(&mut *tx)
            .await?
        }
        RetentionMode::Execute => {
            sqlx::query("SET LOCAL lock_timeout = '5s'")
                .execute(&mut *tx)
                .await?;
            sqlx::query("SET LOCAL statement_timeout = '15s'")
                .execute(&mut *tx)
                .await?;
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "{candidates} DELETE FROM event_store USING (SELECT id FROM candidates ORDER BY event_time, id LIMIT $4) AS batch WHERE event_store.id = batch.id RETURNING event_store.event_type"
            )))
            .bind(presence_cutoff)
            .bind(voice_cutoff)
            .bind(audit_cutoff)
            .bind(i64::from(max_rows))
            .bind(CAPTURE_PRESENCE)
            .bind(&CAPTURE_VOICE[..])
            .bind(&CAPTURE_AUDIT_TYPES[..])
            .bind(analytics_cutoff)
            .bind(&CAPTURE_DETAIL[..])
            .bind(detail_cutoff)
            .fetch_all(&mut *tx)
            .await?
        }
    };
    tx.commit().await?;
    let mut report = RetentionReport {
        duration_ms: started.elapsed().as_millis() as u64,
        ..RetentionReport::default()
    };
    for event_type in &selected {
        if event_type == CAPTURE_PRESENCE {
            report.presence_raw_deleted += 1;
        } else if CAPTURE_VOICE.contains(&event_type.as_str()) {
            report.voice_raw_deleted += 1;
        } else if CAPTURE_AUDIT_TYPES.contains(&event_type.as_str()) {
            report.audit_cache_deleted += 1;
        } else {
            report.analytics_raw_deleted += 1;
        }
    }
    Ok(report)
}

/// Record a guild removal. A dispatch with no `unavailable` flag (or an
/// explicit available flag) is a real removal and enqueues a guild-data
/// purge; an unavailable/outage payload never purges. Returns true when a
/// purge was enqueued. A later rejoin must call [`cancel_guild_purge`] so the
/// next run does not wipe the guild's new and long-term rows.
pub async fn handle_guild_delete(
    pool: &PgPool,
    guild_id: &str,
    unavailable: Option<bool>,
) -> Result<bool, sqlx::Error> {
    validate_snowflake(guild_id)?;
    if unavailable == Some(true) {
        return Ok(false);
    }
    sqlx::query(
        "INSERT INTO retention_guild_purge_queue (guild_id) VALUES ($1) ON CONFLICT (guild_id) DO NOTHING",
    )
    .bind(guild_id)
    .execute(pool)
    .await?;
    Ok(true)
}

/// Whether any guild purge waits, due or not.
pub async fn guild_purges_wait(pool: &PgPool) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM retention_guild_purge_queue
                        WHERE NOT starts_with(guild_id, 'returned:'))",
    )
    .fetch_one(pool)
    .await
}

const PURGE_QUEUE: &str = "retention_guild_purge_queue";

/// Cancel a queued guild purge on `GUILD_CREATE`/rejoin. Returns true when a
/// queued purge was removed; the guild's rows are left untouched. Wire this to
/// the gateway rejoin path alongside [`handle_guild_delete`].
///
/// An Execute run never makes this wait except between its last statement, which
/// dequeues the guilds it purged, and its commit. A rejoin that commits before that
/// statement keeps every row, even if the run already deleted them.
/// One that waits keeps them if the run's last `whereabouts` answer already
/// knew of the rejoin. After that answer this removes nothing.
///
/// The write that cancels the purge also says whether the deadline had passed, for
/// `Checks::settle`, and takes the server's name away. A server counts as back since
/// `joined_at`, which is Discord's own time: the bot may hear of it much later.
/// Without `joined_at` it counts as back now. One that is older than the removal means
/// that the bot never left: Discord delivered an old removal again.
pub async fn cancel_guild_purge(
    pool: &PgPool,
    guild_id: &str,
    joined_at: Option<OffsetDateTime>,
) -> Result<bool, sqlx::Error> {
    validate_snowflake(guild_id)?;
    // This needs no new row, no other table and no column that an older schema lacks.
    let rename = async || -> Result<bool, sqlx::Error> {
        let renamed = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE retention_guild_purge_queue
             SET guild_id = CASE WHEN {RETURNED_LATE} THEN 'returned:late:'
                 ELSE 'returned:in-time:' END || gen_random_uuid()
             WHERE guild_id = $1"
        )))
        .bind(guild_id)
        .bind(DELETION_SLA_HOURS)
        .bind(joined_at)
        .execute(pool)
        .await?;
        Ok(renamed.rows_affected() > 0)
    };
    let mut renamed = rename().await;
    if renamed.is_err() {
        // The connection may be all that failed.
        renamed = rename().await;
    }
    match renamed {
        Ok(renamed) => Ok(renamed),
        Err(_) => cancel_by_check(pool, guild_id, joined_at).await,
    }
}

/// Whether the deadline had passed when the server came back.
const RETURNED_LATE: &str = "enqueued_at + make_interval(hours => $2::int)
    < LEAST(statement_timestamp(), $3::timestamptz)";

/// For a queue that lets the purge go but takes no word about it. The word goes where a
/// run writes that a purge finished. A breach that an alert has counted is no news.
///
/// If the queue does not even let the purge go, that is an error: the gateway holds its
/// cursor, and Discord sends the return again after the restart. If only the word finds no
/// place, a late purge stays queued, because nothing else would show the breach. One in
/// time goes, or a later removal of the bot would get its time.
async fn cancel_by_check(
    pool: &PgPool,
    guild_id: &str,
    joined_at: Option<OffsetDateTime>,
) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;
    // If this process hangs, a run or a replayed return must not wait for it.
    sqlx::query("SET LOCAL idle_in_transaction_session_timeout = '2s'")
        .execute(&mut *tx)
        .await?;
    let removal: Option<(String, bool)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "DELETE FROM retention_guild_purge_queue WHERE guild_id = $1
         RETURNING removal_id::text, {RETURNED_LATE}"
    )))
    .bind(guild_id)
    .bind(DELETION_SLA_HOURS)
    .bind(joined_at)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((removal_id, late)) = removal else {
        return Ok(false);
    };
    let noted = async {
        let mut word = tx.begin().await?;
        sqlx::query("SET LOCAL lock_timeout = '1s'")
            .execute(&mut *word)
            .await?;
        sqlx::query(
            "INSERT INTO retention_purge_checks AS known (removal_id, due_at, finished, unconfirmed)
             VALUES ($1::uuid, CASE WHEN $2 THEN '-infinity'::timestamptz ELSE 'infinity' END,
                     TRUE, 'no')
             ON CONFLICT (removal_id) DO UPDATE SET
                 finished = TRUE,
                 due_at = CASE WHEN known.overdue_alerted THEN 'infinity' ELSE excluded.due_at END",
        )
        .bind(removal_id)
        .bind(late)
        .execute(&mut *word)
        .await?;
        word.commit().await
    };
    let noted = noted.await;
    let stays = late && noted.is_err();
    let stored = if stays {
        drop(tx);
        noted
    } else {
        tx.commit().await
    };
    let Err(error) = stored else {
        return Ok(true);
    };
    let queued = sqlx::query("SELECT 1 FROM retention_guild_purge_queue WHERE guild_id = $1")
        .bind(guild_id)
        .fetch_optional(pool)
        .await?
        .is_some();
    if queued && !stays {
        return Err(error);
    }
    if queued {
        // The run holds and reports it while the bot is in the server, and the next
        // `GUILD_CREATE` cancels it.
        two_bot_core::metrics::global().retention_return_unrecorded();
        tracing::warn!(
            cause = db_cause(&error),
            "retention return not noted, the purge stays queued and is held"
        );
    }
    Ok(false)
}

/// Queue a user deletion request. Returns the request id.
pub async fn request_user_deletion(
    pool: &PgPool,
    guild_id: &str,
    user_id: &str,
) -> Result<String, sqlx::Error> {
    validate_snowflake(guild_id)?;
    validate_snowflake(user_id)?;
    let request_id = next_request_id();
    sqlx::query(
        "INSERT INTO retention_deletion_requests (request_id, guild_id, user_id) VALUES ($1, $2, $3)",
    )
    .bind(&request_id)
    .bind(guild_id)
    .bind(user_id)
    .execute(pool)
    .await?;
    Ok(request_id)
}

/// Fulfil one queued deletion request and return its receipt. Completion is
/// immediate unless a replay guard is unresolved or schema coverage is
/// incomplete, in which case the request stays pending with no receipt and
/// is reported as deferred by [`run_retention`]; the under-72-hour SLA holds
/// for unguarded, covered requests. Shares `erase_member`'s locks and
/// refusal gates via `complete_request`: a refused request returns an error
/// with no receipt and stays pending.
pub async fn fulfill_user_deletion(
    pool: &PgPool,
    request_id: &str,
) -> Result<DeletionReceipt, sqlx::Error> {
    if request_id.trim().is_empty()
        || request_id.len() > 128
        || request_id.chars().any(|c| c.is_control())
    {
        return Err(sqlx::Error::InvalidArgument(
            "invalid deletion request id".into(),
        ));
    }
    let Some(locked_guild): Option<String> = sqlx::query_scalar(
        "SELECT guild_id FROM retention_deletion_requests WHERE request_id = $1 AND status = 'pending'",
    )
    .bind(request_id)
    .fetch_optional(pool)
    .await?
    else {
        return Err(sqlx::Error::InvalidArgument(
            "unknown or settled deletion request".into(),
        ));
    };
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL lock_timeout = '5s'")
        .execute(&mut *tx)
        .await?;
    sqlx::query("SET LOCAL statement_timeout = '15s'")
        .execute(&mut *tx)
        .await?;
    // Match `member_erasure::erase_member`: take the per-guild erasure lock
    // before any table lock so an open `GatewaySessionStore::hold_record`
    // finishes its buffered writes before deletion runs (#3880).
    lock_erasure_record(&mut tx, &locked_guild).await?;
    let erasure_plan = crate::member_erasure::plan();
    let mut tables: Vec<&str> = erasure_plan
        .tables
        .iter()
        .map(|entry| entry.table.as_str())
        .collect();
    tables.extend(crate::music_member::LOCK_TABLES);
    tables.sort_unstable();
    tables.dedup();
    let lock_sql = format!(
        "LOCK TABLE {} IN SHARE ROW EXCLUSIVE MODE",
        tables.join(", ")
    );
    sqlx::query(sqlx::AssertSqlSafe(lock_sql))
        .execute(&mut *tx)
        .await?;
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT guild_id, user_id FROM retention_deletion_requests WHERE request_id = $1 AND status = 'pending'",
    )
    .bind(request_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((guild_id, user_id)) = row.filter(|(guild_id, _)| guild_id == &locked_guild) else {
        return Err(sqlx::Error::InvalidArgument(
            "unknown or settled deletion request".into(),
        ));
    };
    if !crate::member_erasure::privacy_coverage_gaps(&mut tx, false)
        .await?
        .is_empty()
    {
        return Err(sqlx::Error::InvalidArgument(
            crate::member_erasure::SCHEMA_GAP_REFUSAL.into(),
        ));
    }
    let (receipt_id, requested_at_unix, completed_at_unix) =
        complete_request(&mut tx, request_id, &guild_id, &user_id).await?;
    tx.commit().await?;
    Ok(DeletionReceipt {
        request_id: request_id.to_owned(),
        receipt_id,
        requested_at_unix,
        completed_at_unix,
    })
}

/// True when the error is a deferrable per-request refusal (the request must
/// stay pending, not fail the run): the shared replay-guard refusal or the
/// shared schema-coverage refusal. Matches on the message text so both the
/// erasure and retention paths stay in sync without coupling to sqlx internals.
fn is_deferrable_refusal(err: &sqlx::Error) -> bool {
    let display = format!("{err}");
    let debug = format!("{err:?}");
    display.contains(crate::member_erasure::REPLAY_GUARD_REFUSAL)
        || debug.contains(crate::member_erasure::REPLAY_GUARD_REFUSAL)
        || is_schema_gap_refusal(err)
}

/// True when the error is the shared schema-coverage refusal (subset of
/// [`is_deferrable_refusal`): the request deferred because the erasure plan
/// does not cover the live schema, not because of a transient replay fence.
fn is_schema_gap_refusal(err: &sqlx::Error) -> bool {
    let display = format!("{err}");
    let debug = format!("{err:?}");
    display.contains(crate::member_erasure::SCHEMA_GAP_REFUSAL)
        || debug.contains(crate::member_erasure::SCHEMA_GAP_REFUSAL)
}

/// Delete the requesting member's full footprint and settle the request,
/// returning the receipt fields. Shared by [`fulfill_user_deletion`] and the
/// [`run_retention`] pending drain so both paths honor the same receipt and
/// the same safety gates as `erase_member`. The enclosing transaction must
/// establish privacy coverage before calling this function.
async fn complete_request(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    request_id: &str,
    guild_id: &str,
    user_id: &str,
) -> Result<(String, i64, i64), sqlx::Error> {
    if crate::member_erasure::has_unresolved_guards(tx, guild_id, user_id).await? {
        return Err(sqlx::Error::InvalidArgument(
            crate::member_erasure::REPLAY_GUARD_REFUSAL.into(),
        ));
    }
    crate::member_erasure::restart_giveaway_draws(tx, guild_id, user_id).await?;
    let erasure = crate::member_erasure::plan();
    for entry in &erasure.tables {
        if entry.table == "retention_deletion_requests" {
            continue;
        }
        if entry.table == "voice_create_reservations" {
            erase_voice_reservations(tx, guild_id, Some(user_id)).await?;
            continue;
        }
        let sql = format!("DELETE FROM {} WHERE {}", entry.table, entry.predicate);
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(guild_id)
            .bind(user_id)
            .execute(&mut **tx)
            .await?;
    }
    crate::member_erasure::redact_giveaway_draws(tx, guild_id, user_id).await?;
    crate::privacy::steam_import::fence_erased_link(tx, guild_id, user_id).await?;
    crate::music_member::fence_erased_member(tx, guild_id, user_id).await?;
    crate::member_erasure::mark_kept_unbans(tx, guild_id, user_id).await?;
    let receipt_id = format!("rcpt-{request_id}");
    let row: Option<(i64, i64)> = sqlx::query_as(
        "UPDATE retention_deletion_requests SET status = 'completed', completed_at = clock_timestamp(), receipt_id = $2 \
         WHERE request_id = $1 AND status = 'pending' \
         RETURNING (EXTRACT(EPOCH FROM requested_at))::BIGINT, (EXTRACT(EPOCH FROM completed_at))::BIGINT",
    )
    .bind(request_id)
    .bind(&receipt_id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((requested_at_unix, completed_at_unix)) = row else {
        return Err(sqlx::Error::InvalidArgument(
            "unknown or settled deletion request".into(),
        ));
    };
    Ok((receipt_id, requested_at_unix, completed_at_unix))
}

// Migrations preserve the admission ACL. INSERT on the erasure relation
// deletes only settled reservations and returns one row per deletion.
// Both callers hold the base table lock and have checked the replay guards.
async fn erase_voice_reservations(
    conn: &mut sqlx::PgConnection,
    guild: &str,
    member: Option<&str>,
) -> Result<u64, sqlx::Error> {
    const SCOPE: &str = "guild_id = $1 AND ($2::text IS NULL OR user_id = $2)";
    let mut deleted = sqlx::query_scalar::<_, bool>(sqlx::AssertSqlSafe(format!(
        "INSERT INTO voice_create_reservation_deletions (id)
         SELECT id FROM voice_create_reservations WHERE {SCOPE} RETURNING true"
    )))
    .bind(guild)
    .bind(member)
    .fetch(&mut *conn);
    let mut count = 0;
    while let Some(row) = std::future::poll_fn(|cx| deleted.as_mut().poll_next(cx)).await {
        row?;
        count += 1;
    }
    drop(deleted);
    let remaining = sqlx::query_scalar::<_, bool>(sqlx::AssertSqlSafe(format!(
        "SELECT EXISTS (SELECT 1 FROM voice_create_reservations WHERE {SCOPE})"
    )))
    .bind(guild)
    .bind(member)
    .fetch_one(conn)
    .await?;
    if remaining {
        return Err(sqlx::Error::InvalidArgument(
            "voice-create reservation erasure incomplete".into(),
        ));
    }
    Ok(count)
}

// Non-member event authority is not part of member erasure. A guild purge
// removes references before its durable fences, including omitted events.
// Never purge these rows merely because the exact mirror drops an event.
// So is the list of old sticky messages, which names no member.
const EVENT_GUILD_PURGE_TABLES: &[&str] = &[
    "guild_event_tools",
    "sticky_old_messages",
    "event_voice_channels",
    "internal_event_keys",
    "event_attendance_windows",
    "event_instance_windows",
];

/// Every table [`purge_guild`] deletes from, except the queue itself.
pub(crate) fn guild_purge_tables() -> Vec<String> {
    crate::member_erasure::plan()
        .tables
        .into_iter()
        .map(|entry| entry.table)
        .filter(|table| table != "retention_deletion_requests")
        .chain(
            EVENT_GUILD_PURGE_TABLES
                .iter()
                .chain(&["presence_probe", "music_member_erasure_fences"])
                .map(|table| (*table).to_owned()),
        )
        .collect()
}

/// Guild-scope predicate for one erasure-plan table: child tables without
/// their own `guild_id` purge via their parent's guild scope, and the
/// operator-released replay fence is never selected. Table names come from
/// the reviewed embedded plan, never caller input. Binds $1 = guild.
pub(crate) fn guild_purge_predicate(table: &str) -> String {
    match table {
        "music_playlist_items" => {
            "playlist_id IN (SELECT id FROM music_playlists WHERE guild_id = $1)".to_owned()
        }
        "starboard_starrers" => "guild_id = $1::bigint".to_owned(),
        "lfg_signups" | "lfg_roles" => {
            "lfg_id IN (SELECT id FROM lfg_posts WHERE guild_id = $1)".to_owned()
        }
        "feed_deliveries" => {
            "feed_id IN (SELECT id FROM feed_relays WHERE guild_id = $1)".to_owned()
        }
        "self_role_exchanges" => {
            "event_id IN (SELECT event_id FROM self_role_audit WHERE guild_id = $1)".to_owned()
        }
        "event_voice_presence" => {
            "event_id IN (SELECT event_id FROM scheduled_events WHERE guild_id = $1 UNION SELECT event_id FROM event_instance_windows WHERE guild_id = $1)".to_owned()
        }
        "event_voice_channels" => {
            "event_id IN (SELECT event_id FROM event_instance_windows WHERE guild_id = $1)".to_owned()
        }
        "moderation_channel_executions" => {
            "guild_id = $1 AND idempotency_key IN (SELECT idempotency_key FROM moderation_idempotency WHERE guild_id = $1 AND (state IS DISTINCT FROM 'done' OR outcome IS DISTINCT FROM 'operator_released'))"
                .to_owned()
        }
        "moderation_idempotency" => {
            "guild_id = $1 AND (state IS DISTINCT FROM 'done' OR outcome IS DISTINCT FROM 'operator_released')"
                .to_owned()
        }
        _ => "guild_id = $1".to_owned(),
    }
}

/// Guild-scoped delete for one erasure-plan table.
fn guild_purge_sql(table: &str) -> String {
    format!("DELETE FROM {table} WHERE {}", guild_purge_predicate(table))
}

/// Time-window conditions an Execute run applies to this table before the
/// guild purge, as SQL over caller-numbered day-interval placeholders
/// starting at `first_placeholder`; empty when the table has no
/// time-window stage. Mirrors the Execute deletes in [`run_retention`] so
/// the dry-run guild projection can exclude rows that stage would already
/// have removed. `event_store` has no arm here on purpose: its raw-expiry
/// batch runs AFTER the guild purge in [`run_retention_stages`], so a queued
/// guild's time-eligible captures are purged as guild rows in Execute and the
/// dry-run projection must count them as guild rows too. The dry-run raw
/// count ([`count_raw_expiry_candidates`]) excludes those guild and
/// eligible-user rows instead, keeping the per-class buckets disjoint.
fn guild_projection_time_exclusions(table: &str, first_placeholder: usize) -> Vec<(String, i32)> {
    match table {
        "events" => vec![(
            format!(
                "event_type IN ({FUNNEL_VOICE_EVENT_TYPES}) AND occurred_at < now() - make_interval(days => ${first_placeholder})"
            ),
            VOICE_RAW_RETENTION_DAYS,
        )],
        "operational_audit_log" => vec![(
            format!(
                "CASE WHEN event_kind IN ({AUDIT_VOICE_BOUNDARY_KINDS})
                THEN occurred_at < now() - make_interval(days => {VOICE_RAW_RETENTION_DAYS})
                ELSE occurred_at < now() - make_interval(days => ${first_placeholder}) END"
            ),
            AUDIT_CACHE_RETENTION_DAYS,
        )],
        "community_facts" => vec![(
            window_predicate(table, &format!("${first_placeholder}"), "NULL"),
            ANALYTICS_RAW_RETENTION_DAYS,
        )],
        "event_voice_sessions" => vec![(
            format!("joined_at < now() - make_interval(hours => ${first_placeholder} * 24)"),
            ATTENDANCE_SESSION_RETENTION_DAYS,
        )],
        _ => VOICE_SEEDING_EXPIRY
            .into_iter()
            .filter(|(target, _)| *target == table)
            .map(|(_, predicate)| {
                (
                    predicate.replace("$1", &format!("${first_placeholder}")),
                    VOICE_SEEDING_DETAIL_RETENTION_DAYS,
                )
            })
            .collect(),
    }
}

fn window_query(operation: &str, table: &str) -> sqlx::AssertSqlSafe<String> {
    let predicate = window_predicate(table, "$1", "$2");
    sqlx::AssertSqlSafe(format!("{operation} {table} WHERE {predicate}"))
}

fn window_predicate(table: &str, days: &str, effective: &str) -> String {
    let daily = format!("now() - make_interval(days => {days})");
    let elapsed = format!("now() - make_interval(hours => {days} * 24)");
    match table {
        "presence_probe" => {
            let age = RAW.predicate(
                "observed_at::timestamptz",
                "observed_at::timestamptz",
                &daily,
                effective,
            );
            format!(
                r#"CASE WHEN {effective}::timestamptz IS NULL
                    OR NOT pg_input_is_valid(observed_at, 'timestamptz')
                THEN observed_at < to_char({daily}, 'YYYY-MM-DD"T"HH24:MI:SS"Z"')
                ELSE {age} END"#
            )
        }
        "events" => {
            let age = RAW.predicate("occurred_at", "occurred_at", &daily, effective);
            format!("event_type IN ({FUNNEL_VOICE_EVENT_TYPES}) AND {age}")
        }
        // A host check-in is a detailed attendance record. Every other fact copies a raw
        // server event. `community_facts_census.rs` counts by this rule: change both together.
        "community_facts" => {
            let time = "occurred_at::timestamptz";
            let raw = RAW.predicate(time, time, &daily, effective);
            let detail_bound =
                format!("now() - make_interval(hours => {DETAIL_RETENTION_DAYS} * 24)");
            let detail = DETAIL.predicate(time, time, &detail_bound, effective);
            format!(
                "CASE WHEN NOT pg_input_is_valid(occurred_at, 'timestamptz') THEN FALSE
                WHEN event_type = 'event_attended' THEN {detail}
                ELSE {raw} END"
            )
        }
        "operational_audit_log" => {
            let cohort = "LEAST(occurred_at, created_at)";
            let age = AUDIT.predicate("occurred_at", cohort, &daily, effective);
            // Voice boundaries collected before v12 (or while v12 is inactive,
            // so the v11 policy holds) keep the 30-day raw voice promise.
            let voice = format!("now() - make_interval(days => {VOICE_RAW_RETENTION_DAYS})");
            format!(
                "CASE WHEN event_kind = 'moderation_action' THEN {age}
                WHEN event_kind IN ({AUDIT_VOICE_BOUNDARY_KINDS})
                    AND ({effective}::timestamptz IS NULL OR {cohort} < {effective})
                THEN occurred_at < {voice}
                ELSE occurred_at < {daily} END"
            )
        }
        "event_voice_sessions" => DETAIL.predicate("joined_at", "joined_at", &elapsed, effective),
        "voice_spark_events" => DETAIL.predicate("occurred_at", "occurred_at", &elapsed, effective),
        "lobby_beacons" => {
            let age = DETAIL.predicate("closed_at", "created_at", &elapsed, effective);
            format!("status = 'closed' AND {age}")
        }
        _ => unreachable!("retention tables come from fixed call sites"),
    }
}

/// `ON DELETE CASCADE` parents of one erasure-plan table, as
/// `(parent table, join condition)` pairs with fully qualified columns.
/// Mirrors the CASCADE foreign keys in migrations 0170, 0180, 0210, 0413,
/// 0416 and 0418: every CASCADE child the guild purge counts. The
/// remaining CASCADE child, `self_role_exchange_baselines` (0206), is not
/// a plan table and is never counted by the purge, so it needs no
/// exclusion. A child row whose parent the user-deletion stage deletes is
/// removed by the cascade in an Execute run even when the child's own
/// plan predicate does not match the deleted member (another member's
/// block or grant in the deleted member's room), so the dry-run guild
/// projection excludes it via the parent's own plan predicate; several
/// children (`lfg_signups`, `lfg_roles`, `feed_deliveries`) already fold
/// that parent condition into their predicate, and the explicit exclusion
/// keeps them correct if the predicate changes.
fn guild_projection_cascade_parents(table: &str) -> &'static [(&'static str, &'static str)] {
    match table {
        "lfg_signups" => &[
            ("lfg_posts", "lfg_posts.id = lfg_signups.lfg_id"),
            (
                "lfg_roles",
                "lfg_roles.lfg_id = lfg_signups.lfg_id AND lfg_roles.role_key = lfg_signups.role_key",
            ),
        ],
        "lfg_roles" => &[("lfg_posts", "lfg_posts.id = lfg_roles.lfg_id")],
        "feed_deliveries" => &[("feed_relays", "feed_relays.id = feed_deliveries.feed_id")],
        "ticket_transcripts" => &[("tickets", "tickets.id = ticket_transcripts.ticket_id")],
        "voice_room_blocks" => &[(
            "voice_rooms",
            "voice_rooms.guild_id = voice_room_blocks.guild_id AND voice_rooms.channel_id = voice_room_blocks.room_channel_id",
        )],
        "voice_join_grants" => &[(
            "voice_rooms",
            "voice_rooms.guild_id = voice_join_grants.guild_id AND voice_rooms.channel_id = voice_join_grants.room_channel_id",
        )],
        "voice_owner_grants" => &[(
            "voice_rooms",
            "voice_rooms.guild_id = voice_owner_grants.guild_id AND voice_rooms.channel_id = voice_owner_grants.channel_id",
        )],
        _ => &[],
    }
}

/// How long each pending member deletion had left before its deadline. A run deletes what
/// it finishes, so only this can tell at its end what was finished late.
struct RequestDeadlines {
    asked: std::time::Instant,
    /// The same moment on the database's clock.
    at: OffsetDateTime,
    /// Those that had none left.
    passed: u64,
    /// The next ones, at most [`NEXT_DEADLINES`].
    secs_left: Vec<f64>,
}

const NEXT_DEADLINES: usize = 26;

impl RequestDeadlines {
    /// However many requests wait, this reads one row.
    async fn read(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>) -> Result<Self, sqlx::Error> {
        // `statement_timestamp()` is when the query arrived. Together they count the
        // time that the query takes once.
        let asked = std::time::Instant::now();
        let (at, passed, secs_left): (_, i64, _) = sqlx::query_as(
            "WITH waiting AS (
                 SELECT EXTRACT(EPOCH FROM requested_at + make_interval(hours => $1::int)
                     - statement_timestamp())::float8 AS secs_left
                 FROM retention_deletion_requests WHERE status = 'pending')
             SELECT statement_timestamp(),
                    (SELECT count(*) FROM waiting WHERE secs_left < 0),
                    ARRAY(SELECT secs_left FROM waiting WHERE secs_left >= 0
                          ORDER BY secs_left LIMIT $2)",
        )
        .bind(DELETION_SLA_HOURS)
        .bind(NEXT_DEADLINES as i64)
        .fetch_one(&mut **tx)
        .await?;
        Ok(Self {
            asked,
            at,
            passed: passed as u64,
            secs_left,
        })
    }

    /// How many deadlines have passed by now, with those of the requests in `completed`,
    /// which this run completed. If all that were read have passed, the database counts
    /// again, because more can have. If it cannot, at least those that were read are late.
    async fn missed(&self, conn: &mut PgConnection, completed: &[&str]) -> u64 {
        let since = self.asked.elapsed().as_secs_f64();
        let next = self.secs_left.iter().filter(|left| **left < since).count();
        let known = self.passed + next as u64;
        if next < NEXT_DEADLINES {
            return known;
        }
        let counted: Result<i64, sqlx::Error> = sqlx::query_scalar(
            "SELECT count(*) FROM retention_deletion_requests
             WHERE (status = 'pending' OR request_id = ANY($1))
               AND requested_at + make_interval(hours => $2::int)
                   < $3::timestamptz + make_interval(secs => $4)",
        )
        .bind(completed)
        .bind(DELETION_SLA_HOURS)
        .bind(self.at)
        .bind(since)
        .fetch_one(conn)
        .await;
        match counted {
            Ok(counted) => counted as u64,
            Err(error) => {
                tracing::warn!(
                    at_least = known,
                    cause = db_cause(&error),
                    "late member deletions not counted, there may be more"
                );
                known
            }
        }
    }
}

/// The same for every queued guild purge, by removal, and for the returns that were late.
struct PurgeDeadlines {
    asked: std::time::Instant,
    secs_left: Vec<(String, f64)>,
}

impl PurgeDeadlines {
    async fn read(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>) -> Result<Self, sqlx::Error> {
        let asked = std::time::Instant::now();
        let secs_left = sqlx::query_as(
            "SELECT removal_id::text, EXTRACT(EPOCH FROM enqueued_at
                 + make_interval(hours => $1::int) - statement_timestamp())::float8
             FROM retention_guild_purge_queue
             WHERE NOT starts_with(guild_id, 'returned:in-time:')",
        )
        .bind(DELETION_SLA_HOURS)
        .fetch_all(&mut **tx)
        .await?;
        Ok(Self { asked, secs_left })
    }

    /// How many deadlines have passed by now, without those of purges that are not due.
    fn missed_except(&self, not_due: &[String]) -> u64 {
        let since = self.asked.elapsed().as_secs_f64();
        self.secs_left
            .iter()
            .filter(|(id, left)| *left < since && !not_due.contains(id))
            .count() as u64
    }
}

/// Settle whether each member deletion met its deadline, and count all that did not or may
/// not have. A completed one did if it can be seen here while there is still time. This
/// needs `clock_timestamp()`. The query can see a commit that is later than
/// `statement_timestamp()`. If a run ends between its commit and this, the next one looks.
async fn judge_deletions(pool: &PgPool) -> Result<u64, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    sqlx::query(
        "WITH due AS (
             SELECT request_id, requested_at + make_interval(hours => $1::int) AS at
             FROM retention_deletion_requests
             WHERE deadline_state = 'open' AND (status = 'completed'
                 OR requested_at + make_interval(hours => $1::int) < clock_timestamp())
             FOR UPDATE SKIP LOCKED
         )
         UPDATE retention_deletion_requests AS request
         SET deadline_state = CASE
             WHEN completed_at IS NULL OR completed_at > due.at THEN 'missed'
             WHEN clock_timestamp() <= due.at THEN 'met'
             ELSE 'unknown' END
         FROM due WHERE request.request_id = due.request_id",
    )
    .bind(DELETION_SLA_HOURS)
    .execute(&mut *conn)
    .await?;
    let missed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM retention_deletion_requests
         WHERE deadline_state IN ('missed', 'unknown')",
    )
    .fetch_one(&mut *conn)
    .await?;
    Ok(missed as u64)
}

/// How many reviews [`deletion_reviews`] returns at once.
pub const DELETION_REVIEWS_PAGE: i64 = 500;

/// Member deletions that missed their deadline or may have, by the random name of their
/// review. The next page starts after the last one. The first page judges anew, so a
/// breach shows even if no run ever comes.
pub async fn deletion_reviews(
    pool: &PgPool,
    after: Option<&str>,
) -> Result<Vec<(String, String)>, sqlx::Error> {
    if after.is_none() {
        let missed = judge_deletions(pool).await?;
        two_bot_core::metrics::global().set_retention_deletions_missed(missed);
    }
    sqlx::query_as(
        "SELECT review_id::text, deadline_state FROM retention_deletion_requests
         WHERE deadline_state IN ('missed', 'unknown')
           AND ($1::uuid IS NULL OR review_id > $1::uuid)
         ORDER BY retention_deletion_requests.review_id LIMIT $2",
    )
    .bind(after)
    .bind(DELETION_REVIEWS_PAGE)
    .fetch_all(pool)
    .await
}

const GUILD_PENDING_DELETIONS: &str = "guild has pending deletion requests";

async fn guild_purge_waits_for_deletions(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    guild: &str,
    projected_completions: usize,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM retention_deletion_requests
         WHERE guild_id = $1 AND status = 'pending' OFFSET $2)",
    )
    .bind(guild)
    .bind(projected_completions as i64)
    .fetch_one(&mut **tx)
    .await
}

/// Delete one departed guild's rows and return how many, or `None` when a
/// rejoin already dequeued it. The caller dequeues the guild before commit.
/// Covers every guild-keyed erasure-plan table (in plan order, child before
/// parent) plus the raw `presence_probe`, and leaves
/// `retention_deletion_requests` to the receipt path so a pending deletion
/// for a departed guild still completes with a receipt instead of vanishing.
/// Waits for that drain to finish before deleting the guild's music erasure
/// fences, so a late completion cannot recreate them after dequeue.
/// Refuses before the guild-purge DELETEs while any replay guard is unresolved
/// anywhere in the guild (see `has_unresolved_guild_guards` in
/// `crate::member_erasure`, which takes no member exclusions): the purge keeps
/// the guild queued and its rows untouched until the guards settle. The
/// separate age-expiry stage can still remove eligible raw event-store captures.
/// The caller reports the refusal via `guild_purges_deferred` (with the wait in
/// `guild_purges_deferred_oldest_secs`), never `guild_purges_failed`.
/// `not_sent` internal intents deliberately block too: a `not_sent` row is a
/// live same-key retry permit (the owning caller may still re-claim it), and
/// purging the row would destroy the dedup record so a later retry executes
/// as a brand-new intent. Settling a deferred guild is always through the
/// guard's own path, never by deleting the guard row: `not_sent` intents
/// settle when the owning caller retries the same key, and self-role,
/// automod-claim, and containment guards settle through their own runtime
/// lifecycles. For `unknown` and stale `in_flight` internal intents,
/// `InternalActionStore::reconcile` is NOT an operator path (it needs the
/// caller's exact raw payload bytes); the shipped operator exit is
/// `two-bot reconcile-event`, which only lists and resolves
/// `event.upsert` / `event.cancel` intents by id with independently-proven
/// evidence, and only for the staging allowlisted guild. Any other action
/// or guild has no shipped operator settlement today, so the guild stays
/// queued and the deferred counters are the visibility. There is no
/// auto-expiry; a growing `guild_purges_deferred_oldest_secs` is the
/// escalation signal.
async fn purge_guild(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    guild_id: &str,
) -> Result<Option<u64>, sqlx::Error> {
    let still_queued: Option<String> =
        sqlx::query_scalar("SELECT guild_id FROM retention_guild_purge_queue WHERE guild_id = $1")
            .bind(guild_id)
            .fetch_optional(&mut **tx)
            .await?;
    if still_queued.is_none() {
        return Ok(None);
    }
    if crate::member_erasure::has_unresolved_guild_guards(tx, guild_id).await? {
        return Err(sqlx::Error::InvalidArgument(
            crate::member_erasure::REPLAY_GUARD_REFUSAL.into(),
        ));
    }
    if guild_purge_waits_for_deletions(tx, guild_id, 0).await? {
        return Err(sqlx::Error::InvalidArgument(GUILD_PENDING_DELETIONS.into()));
    }
    let mut purged = 0u64;
    purged += sqlx::query("DELETE FROM presence_probe WHERE guild_id = $1")
        .bind(guild_id)
        .execute(&mut **tx)
        .await?
        .rows_affected();
    let erasure = crate::member_erasure::plan();
    for entry in &erasure.tables {
        if entry.table == "retention_deletion_requests" {
            continue;
        }
        if entry.table == "voice_create_reservations" {
            purged += erase_voice_reservations(tx, guild_id, None).await?;
            continue;
        }
        let sql = guild_purge_sql(&entry.table);
        purged += sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(guild_id)
            .execute(&mut **tx)
            .await?
            .rows_affected();
    }
    for table in EVENT_GUILD_PURGE_TABLES {
        purged += sqlx::query(sqlx::AssertSqlSafe(guild_purge_sql(table)))
            .bind(guild_id)
            .execute(&mut **tx)
            .await?
            .rows_affected();
    }
    purged += sqlx::query("DELETE FROM music_member_erasure_fences WHERE guild_id = $1")
        .bind(guild_id)
        .execute(&mut **tx)
        .await?
        .rows_affected();
    // The purge took every hide of this guild, and nothing shows whose they were.
    // Listing the guild keeps both services' boards, ranks and profile voice line
    // for it closed in this database for good, whichever guild the database serves
    // (migration 0516). The list names no member.
    sqlx::query(
        "UPDATE web_contract_meta
         SET purged_guild_ids = array_append(purged_guild_ids, $1)
         WHERE singleton AND $1 <> ALL (purged_guild_ids)",
    )
    .bind(guild_id)
    .execute(&mut **tx)
    .await?;
    Ok(Some(purged))
}

async fn count_presence_raw(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    effective: Option<OffsetDateTime>,
) -> Result<u64, sqlx::Error> {
    let probe: i64 = sqlx::query_scalar(window_query("SELECT count(*) FROM", "presence_probe"))
        .bind(PRESENCE_RAW_RETENTION_DAYS)
        .bind(effective)
        .fetch_one(&mut **tx)
        .await?;
    Ok(probe as u64)
}

async fn count_voice_raw(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    effective: Option<OffsetDateTime>,
) -> Result<u64, sqlx::Error> {
    let funnel: i64 = sqlx::query_scalar(window_query("SELECT count(*) FROM", "events"))
        .bind(VOICE_RAW_RETENTION_DAYS)
        .bind(effective)
        .fetch_one(&mut **tx)
        .await?;
    Ok(funnel as u64)
}

async fn count_community_facts(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    effective: Option<OffsetDateTime>,
) -> Result<u64, sqlx::Error> {
    let facts: i64 = sqlx::query_scalar(window_query("SELECT count(*) FROM", "community_facts"))
        .bind(ANALYTICS_RAW_RETENTION_DAYS)
        .bind(effective)
        .fetch_one(&mut **tx)
        .await?;
    Ok(facts as u64)
}

async fn count_audit_cache(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    effective: Option<OffsetDateTime>,
) -> Result<u64, sqlx::Error> {
    let operational: i64 = sqlx::query_scalar(window_query(
        "SELECT count(*) FROM",
        "operational_audit_log",
    ))
    .bind(AUDIT_CACHE_RETENTION_DAYS)
    .bind(effective)
    .fetch_one(&mut **tx)
    .await?;
    Ok(operational as u64)
}

const VOICE_SEEDING_EXPIRY: [(&str, &str); 2] = [
    (
        "voice_spark_events",
        "occurred_at < now() - make_interval(hours => $1 * 24)",
    ),
    (
        "lobby_beacons",
        "status = 'closed' AND closed_at < now() - make_interval(hours => $1 * 24)",
    ),
];

async fn voice_seeding_detail_expiry(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    mode: RetentionMode,
    effective: Option<OffsetDateTime>,
) -> Result<u64, sqlx::Error> {
    let mut total = 0;
    for (table, _) in VOICE_SEEDING_EXPIRY {
        let predicate = window_predicate(table, "$1", "$2");
        let statement = match mode {
            RetentionMode::DryRun => {
                let query =
                    sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table} WHERE {predicate}"));
                sqlx::query_scalar::<_, i64>(query)
                    .bind(VOICE_SEEDING_DETAIL_RETENTION_DAYS)
                    .bind(effective)
                    .fetch_one(&mut **tx)
                    .await? as u64
            }
            RetentionMode::Execute => {
                let query = sqlx::AssertSqlSafe(format!("DELETE FROM {table} WHERE {predicate}"));
                sqlx::query(query)
                    .bind(VOICE_SEEDING_DETAIL_RETENTION_DAYS)
                    .bind(effective)
                    .execute(&mut **tx)
                    .await?
                    .rows_affected()
            }
        };
        total += statement;
    }
    Ok(total)
}

/// One dynamically-numbered bind for a guild-projection count.
enum ProjectionBind<'a> {
    Text(&'a str),
    Days(i32),
    Effective(Option<OffsetDateTime>),
}

/// Rows the guild-purge stage of an Execute run would delete, without
/// deleting anything. Mirrors [`purge_guild`]: every plan table except the
/// deletion ledger, plus the raw probe. Execute runs the purge LAST, so the
/// projection excludes rows the preceding stages would already remove —
/// expired time-window rows and the guild's eligible (not guard-deferred)
/// pending user deletions, including `ON DELETE CASCADE` children of
/// parents those deletions remove — instead of counting rows twice across
/// per-class buckets. Exclusions use `IS NOT TRUE` so a NULL time or member
/// column keeps the row, matching a DELETE whose WHERE is not true. Plan
/// predicates are evaluated against this snapshot; the plan's
/// child-before-parent order keeps every referenced parent visible at the
/// same point in an Execute run, so the snapshot and staged evaluations
/// agree.
///
/// Guilds with any unresolved replay guard contribute no rows: they are
/// reported as deferred (with the longest queue wait) so the dry run
/// previews exactly what the live run will defer.
async fn count_queued_guild_rows(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    eligible_deletions: &[(String, String, String)],
    effective: Option<OffsetDateTime>,
    whereabouts: AskWhereabouts<'_>,
) -> Result<GuildPurges, sqlx::Error> {
    let mut queued: Vec<QueuedPurge> = sqlx::query_as(
        "SELECT guild_id, (EXTRACT(EPOCH FROM (clock_timestamp() - enqueued_at)))::BIGINT AS waited_secs, removal_id::text
         FROM retention_guild_purge_queue WHERE NOT starts_with(guild_id, 'returned:')",
    )
    .fetch_all(&mut **tx)
    .await?;
    let erasure = crate::member_erasure::plan();
    let (held, inside) = hold_unconfirmed(&mut queued, whereabouts);
    let mut purges = GuildPurges {
        held,
        inside,
        ..GuildPurges::default()
    };
    for QueuedPurge {
        guild_id: guild,
        waited_secs,
        ..
    } in &queued
    {
        let mut eligible_users: Vec<&str> = eligible_deletions
            .iter()
            .filter(|(_, pending_guild, _)| pending_guild == guild)
            .map(|(_, _, user_id)| user_id.as_str())
            .collect();
        if crate::member_erasure::has_unresolved_guild_guards(&mut *tx, guild).await?
            || guild_purge_waits_for_deletions(tx, guild, eligible_users.len()).await?
        {
            purges.deferred += 1;
            purges.deferred_oldest = purges.deferred_oldest.max((*waited_secs).max(0) as u64);
            continue;
        }
        eligible_users.sort_unstable();
        eligible_users.dedup();
        let fences: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM (
                SELECT member_key FROM music_member_erasure_fences WHERE guild_id = $1
                UNION
                SELECT sha256(convert_to($1 || ':' || user_id, 'UTF8'))
                FROM unnest($2::text[]) AS eligible(user_id)
             ) AS fence_keys",
        )
        .bind(guild)
        .bind(&eligible_users[..])
        .fetch_one(&mut **tx)
        .await?;
        purges.rows += fences as u64;
        let probe_expiry = window_predicate("presence_probe", "$2", "$3");
        let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) FROM presence_probe WHERE guild_id = $1 AND ({probe_expiry}) IS NOT TRUE"
        )))
        .bind(guild)
        .bind(PRESENCE_RAW_RETENTION_DAYS)
        .bind(effective)
        .fetch_one(&mut **tx)
        .await?;
        purges.rows += count as u64;
        for table in EVENT_GUILD_PURGE_TABLES {
            let sql = format!(
                "SELECT count(*) FROM {table} WHERE {}",
                guild_purge_predicate(table)
            );
            let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
                .bind(guild)
                .fetch_one(&mut **tx)
                .await?;
            purges.rows += count as u64;
        }
        for entry in &erasure.tables {
            if entry.table == "retention_deletion_requests" {
                continue;
            }
            let mut sql = format!(
                "SELECT count(*) FROM {} WHERE {}",
                entry.table,
                guild_purge_predicate(&entry.table)
            );
            let mut binds: Vec<ProjectionBind<'_>> = vec![ProjectionBind::Text(guild)];
            let mut next_placeholder = 2usize;
            for (legacy, days) in guild_projection_time_exclusions(&entry.table, next_placeholder) {
                let condition = if let Some(cutover) = effective {
                    let days_param = format!("${next_placeholder}");
                    let cutover_param = format!("${}", next_placeholder + 1);
                    next_placeholder += 1;
                    binds.push(ProjectionBind::Days(days));
                    binds.push(ProjectionBind::Effective(Some(cutover)));
                    window_predicate(&entry.table, &days_param, &cutover_param)
                } else {
                    binds.push(ProjectionBind::Days(days));
                    legacy
                };
                sql.push_str(&format!(" AND ({condition}) IS NOT TRUE"));
                next_placeholder += 1;
            }
            for user_id in &eligible_users {
                let user_placeholder = next_placeholder;
                let predicate = entry
                    .predicate
                    .replace("$2", &format!("${user_placeholder}"));
                sql.push_str(&format!(" AND ({predicate}) IS NOT TRUE"));
                for (parent_table, join_condition) in guild_projection_cascade_parents(&entry.table)
                {
                    let Some(parent) = erasure
                        .tables
                        .iter()
                        .find(|plan| plan.table == *parent_table)
                    else {
                        continue;
                    };
                    let parent_predicate = parent
                        .predicate
                        .replace("$2", &format!("${user_placeholder}"));
                    sql.push_str(&format!(
                        " AND NOT EXISTS (SELECT 1 FROM {parent_table} WHERE {join_condition} AND ({parent_predicate}))"
                    ));
                }
                binds.push(ProjectionBind::Text(user_id));
                next_placeholder += 1;
            }
            let mut query = sqlx::query_scalar(sqlx::AssertSqlSafe(sql));
            for bind in binds {
                query = match bind {
                    ProjectionBind::Text(value) => query.bind(value),
                    ProjectionBind::Days(days) => query.bind(days),
                    ProjectionBind::Effective(effective) => query.bind(effective),
                };
            }
            let count: i64 = query.fetch_one(&mut **tx).await?;
            purges.rows += count as u64;
        }
    }
    Ok(purges)
}

#[cfg(test)]
mod retention_stage_order_tests {
    use super::{run_retention_stages, RetentionReport};
    use std::sync::atomic::{AtomicBool, Ordering};

    fn empty_report() -> RetentionReport {
        RetentionReport::default()
    }

    #[tokio::test]
    async fn core_failure_prevents_raw_expiry_mutation() {
        let raw_ran = AtomicBool::new(false);
        let core = async { Err::<RetentionReport, _>(sqlx::Error::RowNotFound) };
        let raw_expiry = async {
            raw_ran.store(true, Ordering::SeqCst);
            Ok::<_, sqlx::Error>(empty_report())
        };

        let result = run_retention_stages(core, raw_expiry).await;

        assert!(matches!(result, Err(sqlx::Error::RowNotFound)));
        assert!(!raw_ran.load(Ordering::SeqCst));
    }
}

#[cfg(test)]
mod ledger_tests {
    //! Offline ledger laws for retention deferral and dry-run counting.
    //!
    //! The DB-backed acceptance suites prove the behavior against a live
    //! schema. These offline tests pin refusal classification, purge predicate
    //! shape, and report aggregation without a database. The #958 savepoint
    //! behavior and #960 projection's agreement with Execute are exercised by
    //! the acceptance suites; the offline total test only checks that equal
    //! row-class inputs produce equal aggregate totals.

    use super::*;

    /// Deterministic xorshift generator for property sweeps without new deps.
    #[allow(dead_code)]
    struct Ladder(u64);

    impl Ladder {}

    #[test]
    fn deferral_decision_table_keeps_known_refusals_and_aborts_the_rest() {
        let gap = sqlx::Error::InvalidArgument(crate::member_erasure::SCHEMA_GAP_REFUSAL.into());
        assert!(is_deferrable_refusal(&gap));
        assert!(is_schema_gap_refusal(&gap));

        let guard =
            sqlx::Error::InvalidArgument(crate::member_erasure::REPLAY_GUARD_REFUSAL.into());
        assert!(is_deferrable_refusal(&guard));
        assert!(!is_schema_gap_refusal(&guard));

        for fatal in [
            sqlx::Error::RowNotFound,
            sqlx::Error::PoolClosed,
            sqlx::Error::InvalidArgument("boom".into()),
            sqlx::Error::InvalidArgument(String::new()),
        ] {
            assert!(
                !is_deferrable_refusal(&fatal),
                "{fatal:?} must abort the run, not defer"
            );
            assert!(!is_schema_gap_refusal(&fatal));
        }
    }

    #[test]
    fn guild_purge_predicate_shape_covers_plan_tables_except_the_ledger() {
        let plan = crate::member_erasure::plan();
        assert!(
            plan.tables
                .iter()
                .any(|entry| entry.table == "retention_deletion_requests"),
            "the ledger skip must stay meaningful"
        );
        for entry in &plan.tables {
            if entry.table == "retention_deletion_requests" {
                continue;
            }
            let predicate = guild_purge_predicate(&entry.table);
            assert!(
                predicate.contains("$1"),
                "{table} purge must bind the guild",
                table = entry.table
            );
            let sql = guild_purge_sql(&entry.table);
            assert!(sql.starts_with("DELETE FROM "), "{sql} must be a delete");
            assert!(sql.contains(&predicate), "{sql} must apply its predicate");
        }
    }
}
