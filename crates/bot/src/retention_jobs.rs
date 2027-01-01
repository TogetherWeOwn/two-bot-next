//! Bounded retention scheduler adapter: the producer/scheduler seam for the
//! rolling-window retention in [`two_bot_cutover::retention`].
//!
//! The gateway lifecycle hook lives in [`crate::gateway`] (real
//! `GUILD_DELETE` dispatches queue a purge with their `unavailable` flag
//! preserved, available `GUILD_CREATE`/rejoin cancels it). This module owns
//! the supervised periodic job: safe configuration parsing plus the
//! [`job`] constructor the [`crate::website_jobs`] supervisor registers.
//!
//! Safety contract: anything but the exact `execute` opt-in is a dry run or
//! parked. A missing setting defaults to dry run; `off`, invalid values and
//! a missing database park the job without attempting destructive work.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};

use sqlx::PgPool;
use two_bot_core::{
    game_activity_store,
    metrics::{self, RetentionBacklog},
    voice_heat_store::{self, VoiceHeatStoreError},
};
use two_bot_cutover::retention::{
    guild_purges_wait, run_retention_with_membership, RetentionMode, RetentionReport, V12Cutover,
    RETENTION_CADENCE_SECONDS,
};

use crate::backfill_retention_chains::render_retention_failure;
use crate::db_log::db_class;
use crate::gateway_failure::FailureClass;
use crate::jobs::{self, ErrorClass, Job};
use crate::membership::{self, Membership};

/// Process-environment key selecting the retention mode. Exact,
/// case-sensitive values only; see [`mode_from_setting`].
pub const MODE_SETTING: &str = "TWO_RETENTION_MODE";

/// Supervised job name, also the `/readyz` status entry.
pub const NAME: &str = "retention";

/// Bounded cadence: fifteen minutes, inside the 60 s..=1 h contract.
const CADENCE: Duration = Duration::from_secs(RETENTION_CADENCE_SECONDS);
/// The time between a run that held server purges because the bot could not tell whether
/// it is out, and the next one, once it can. A purge due before that would be late.
const CADENCE_ONCE_KNOWN: Duration = Duration::from_secs(60);
/// Per-attempt budget: two minutes, positive and no greater than cadence. The questions
/// about the bot's servers come on top, so they take no time from the deletions.
const TIMEOUT: Duration = Duration::from_secs(120).saturating_add(membership::LOOKUPS);

/// Bounded aggregate-expiry page: at most this many candidate guilds visited
/// per pass, so one tick never walks the whole eligible list. Production
/// values stay far inside [`TIMEOUT`]: one pass is tens of single-statement
/// PK-scoped deletes (milliseconds each), so 32 guilds sweep ~16k rows per
/// 15-minute tick (~1.5M/day) and a 1,500-row guild among 40 stale guilds
/// drains in hours, not weeks. Test builds keep small paging fixtures
/// meaningful (see below).
#[cfg(not(test))]
const AGGREGATE_GUILDS_PER_PASS: u32 = 32;
/// Test-only page size: the acceptance fixtures seed 12 guilds and assert
/// each pass visits fewer than all of them, so tests page at 4.
#[cfg(test)]
const AGGREGATE_GUILDS_PER_PASS: u32 = 4;
/// Bounded per-guild delete batch: at most this many stale rows expired per
/// visited guild per pass, so an oversized guild drains across passes
/// without spending the whole attempt budget on one guild. Production
/// batches 500 single-statement ctid deletes per guild; tests keep 10 so
/// the 40-row oversized-guild fixture spans multiple passes.
#[cfg(not(test))]
const AGGREGATE_ROWS_PER_GUILD_PER_PASS: u32 = 500;
/// Test-only row batch; see above.
#[cfg(test)]
const AGGREGATE_ROWS_PER_GUILD_PER_PASS: u32 = 10;

/// Process-local aggregate-expiry continuation, keyed by database name: the
/// guild key the previous pass on that database attempted last. The next pass
/// resumes after it, so consecutive ticks visit later eligible guilds instead
/// of restarting at the first page; the cursor advances in dry-run mode too,
/// where nothing is deleted and only the cursor makes progress. In execute
/// mode the cursor is written per guild immediately before that guild's
/// delete, so a hung delete or supervisor timeout that cancels the pass
/// resumes after the last attempted guild and still reaches the later guilds
/// on the same page. Keying by database keeps disposable test databases
/// isolated (each starts at the first page regardless of test order) while
/// production's single database keeps one cursor. A restart begins again at
/// the first page: rows are never marked expired by the cursor, so at worst
/// a fleet drains from the top again, never with work silently skipped.
static AGGREGATE_EXPIRY_CURSOR: LazyLock<Mutex<HashMap<String, Option<String>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Database key for the expiry cursor: the pool's database name, so each
/// disposable test database continues independently.
fn expiry_cursor_key(pool: &PgPool) -> String {
    pool.connect_options()
        .get_database()
        .unwrap_or_default()
        .to_owned()
}

fn expiry_cursor_get(pool: &PgPool) -> Option<String> {
    let key = expiry_cursor_key(pool);
    AGGREGATE_EXPIRY_CURSOR
        .lock()
        .map(|guard| guard.get(&key).cloned().flatten())
        .unwrap_or_default()
}

fn expiry_cursor_set(pool: &PgPool, last_visited: &str) {
    let key = expiry_cursor_key(pool);
    AGGREGATE_EXPIRY_CURSOR
        .lock()
        .map(|mut guard| guard.insert(key, Some(last_visited.to_owned())))
        .unwrap_or_default();
}

/// Parse the [`MODE_SETTING`] value. Missing means an active dry run (never
/// destructive); `off` parks the job; anything else but the exact `dry-run`
/// and `execute` literals is a configuration refusal that also parks.
pub fn mode_from_setting(value: Option<&str>) -> Result<Option<RetentionMode>, ErrorClass> {
    match value {
        None => Ok(Some(RetentionMode::DryRun)),
        Some("dry-run") => Ok(Some(RetentionMode::DryRun)),
        Some("execute") => Ok(Some(RetentionMode::Execute)),
        Some("off") => Ok(None),
        _ => Err(ErrorClass::Configuration),
    }
}

/// Build a lazy Postgres pool for the retention job without connecting: the
/// first tick fails as [`ErrorClass::Database`] (and retries on the next
/// bounded opportunity) when the database is unreachable. An invalid URL or
/// TLS refusal is a configuration error at registration time.
pub(crate) fn pool_from_url(url: &str) -> Result<PgPool, ErrorClass> {
    use two_bot_core::database_tls::{self, TlsPolicy};

    let tls = std::env::var_os(database_tls::POLICY_SETTING);
    let tls = TlsPolicy::from_setting(tls.as_ref().and_then(|v| v.to_str()))
        .map_err(|_| ErrorClass::Configuration)?;
    two_bot_store::pool::connect_lazy_pool_with_tls(url, tls, 2)
        .map_err(|_| ErrorClass::Configuration)
}

/// Whether a run could not store its alert, and how many returns had left no word when it
/// began. Reported when the run ends, and also when the job's timeout or a panic ends it.
struct AlertUnrecorded(bool, u64);

impl Drop for AlertUnrecorded {
    fn drop(&mut self) {
        metrics::global().set_retention_alert_unrecorded(self.0, self.1);
    }
}

/// The supervised retention job: fixed-phase [`CADENCE`] or [`CADENCE_ONCE_KNOWN`], jittered start,
/// per-attempt [`TIMEOUT`], panic-isolated by the supervisor like every job.
/// The real action calls the existing cutover retention operation; every
/// successful report emits one structured `retention_run` event with the
/// mode and all counters. A partial `Ok` (deferred/overdue deletions, or
/// failed, guard-deferred, unconfirmed or overdue guild purges) logs at WARN so
/// it is never silently reduced to scheduler success. `membership` says which
/// queued guilds the bot is really out of. Schema-coverage gaps
/// defer as `Ok` (counted in `schema_gap_deferrals` for deletions and
/// `guild_purges_failed` for queued guilds, with the gap list in the warn
/// log) and retry after the plan is repaired. Core-lifecycle SQL/connection
/// failures return [`ErrorClass::Database`] before raw expiry runs. A raw-expiry
/// SQL failure is logged after core retention commits, returned as
/// [`ErrorClass::Database`], and retried next cadence.
#[must_use]
pub(crate) fn job(pool: PgPool, mode: RetentionMode, membership: Arc<Membership>) -> Job {
    job_with_cutover(pool, mode, V12Cutover::from_env(), membership)
}

pub(crate) fn job_with_cutover(
    pool: PgPool,
    mode: RetentionMode,
    cutover: V12Cutover,
    membership: Arc<Membership>,
) -> Job {
    let cadence = CADENCE;
    let known = Arc::clone(&membership);
    Job {
        name: NAME,
        cadence,
        cadence_source: Some(Arc::new(move || {
            if known.can_tell_now() {
                CADENCE_ONCE_KNOWN
            } else {
                CADENCE
            }
        })),
        startup_jitter: jobs::startup_jitter(cadence, rand::random()),
        timeout: TIMEOUT,
        action: Arc::new(move || {
            let pool = pool.clone();
            let membership = Arc::clone(&membership);
            Box::pin(async move {
                membership.retention_run_begins();
                // Before READY only Discord's API can say that the bot is in a server whose
                // purge waits. If nobody can, the purge counts as late once it is due.
                let blind =
                    !membership.can_tell() && guild_purges_wait(&pool).await.unwrap_or(false);
                membership.confirm_removals(blind).await;
                let retention = run_retention_with_membership(&pool, mode, cutover, |guilds| {
                    membership.whereabouts(guilds)
                });
                let publish = |report: &RetentionReport| {
                    metrics::global().set_retention_backlog(RetentionBacklog {
                        guild_purges_unconfirmed: report.guild_purges_unconfirmed,
                        guild_purges_overdue: report.guild_purges_overdue,
                        deletions_overdue: report.deletions_overdue,
                    });
                };
                // A dry run raises no alert, so it has nothing to say here.
                let unrecorded = (mode == RetentionMode::Execute).then(|| {
                    AlertUnrecorded(true, metrics::global().retention_returns_unrecorded())
                });
                let retention = retention.await;
                if let Some(mut unrecorded) = unrecorded {
                    unrecorded.0 = match &retention {
                        Ok(report) => report.alert_unrecorded,
                        Err(err) => err.alert_unrecorded(),
                    };
                }
                let report = retention.map_err(|err| {
                    // No later run can count a purge that this one finished late.
                    if let Some(report) = err.settled() {
                        publish(report);
                    }
                    let step = err.step();
                    let failure =
                        render_retention_failure(FailureClass::StoreUnavailable, step, err.cause());
                    tracing::warn!(
                        message = "retention_run_failed",
                        mode = ?mode,
                        class = FailureClass::StoreUnavailable.as_str(),
                        step = step.as_str(),
                        failure = %failure,
                        "retention run aborted on a database error, retryable",
                    );
                    ErrorClass::Database
                })?;
                publish(&report);
                let game_expiry = expire_stale_game_aggregates(&pool, mode).await;
                let heat_expiry = expire_stale_voice_heat(&pool, mode).await;
                let failure = match (game_expiry.is_err(), heat_expiry.is_err()) {
                    (true, true) => Some(
                        "retention run committed; aggregate expiry and voice-heat expiry failed",
                    ),
                    (true, false) => Some("retention run committed; aggregate expiry failed"),
                    (false, true) => Some("retention run committed; voice-heat expiry failed"),
                    (false, false) => None,
                };
                if let Some(failure) = failure {
                    tracing::warn!(
                        message = "retention_run",
                        mode = ?mode,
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
                        guild_purges_deferred_oldest_secs =
                            report.guild_purges_deferred_oldest_secs,
                        guild_purges_fenced = report.guild_purges_fenced,
                        guild_purges_unconfirmed = report.guild_purges_unconfirmed,
                        guild_purges_overdue = report.guild_purges_overdue,
                        deletions_completed = report.deletions_completed,
                        deletions_deferred = report.deletions_deferred,
                        schema_gap_deferrals = report.schema_gap_deferrals,
                        deletions_overdue = report.deletions_overdue,
                        pending_truncated = report.pending_truncated,
                        duration_ms = report.duration_ms,
                        game_aggregate_expiry_failed = game_expiry.is_err(),
                        voice_heat_expiry_failed = heat_expiry.is_err(),
                        "{failure}",
                    );
                    expire_moderation(&pool, mode, cutover).await;
                    return game_expiry.and(heat_expiry);
                }
                let partial = report.guild_purges_failed > 0
                    || report.guild_purges_deferred > 0
                    || report.guild_purges_unconfirmed > 0
                    || report.guild_purges_overdue > 0
                    || report.deletions_deferred > 0
                    || report.deletions_overdue > 0
                    || report.pending_truncated;
                if partial {
                    tracing::warn!(
                        message = "retention_run",
                        mode = ?mode,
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
                        guild_purges_deferred_oldest_secs =
                            report.guild_purges_deferred_oldest_secs,
                        guild_purges_fenced = report.guild_purges_fenced,
                        guild_purges_unconfirmed = report.guild_purges_unconfirmed,
                        guild_purges_overdue = report.guild_purges_overdue,
                        deletions_completed = report.deletions_completed,
                        deletions_deferred = report.deletions_deferred,
                        schema_gap_deferrals = report.schema_gap_deferrals,
                        deletions_overdue = report.deletions_overdue,
                        pending_truncated = report.pending_truncated,
                        duration_ms = report.duration_ms,
                        "retention run completed with pending work",
                    );
                } else {
                    tracing::info!(
                        message = "retention_run",
                        mode = ?mode,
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
                        guild_purges_deferred_oldest_secs =
                            report.guild_purges_deferred_oldest_secs,
                        guild_purges_fenced = report.guild_purges_fenced,
                        guild_purges_unconfirmed = report.guild_purges_unconfirmed,
                        guild_purges_overdue = report.guild_purges_overdue,
                        deletions_completed = report.deletions_completed,
                        deletions_deferred = report.deletions_deferred,
                        schema_gap_deferrals = report.schema_gap_deferrals,
                        deletions_overdue = report.deletions_overdue,
                        pending_truncated = report.pending_truncated,
                        duration_ms = report.duration_ms,
                        "retention run completed",
                    );
                }
                expire_moderation(&pool, mode, cutover).await;
                Ok(())
            })
        }),
    }
}

async fn expire_moderation(pool: &PgPool, mode: RetentionMode, cutover: V12Cutover) {
    use two_bot_cutover::retention::{run_moderation_retention, ModerationSweep};
    const BUDGET: Duration = Duration::from_secs(10);
    let sweep = run_moderation_retention(pool, mode, cutover);
    let cause = match tokio::time::timeout(BUDGET, sweep).await {
        Ok(Ok(report)) if report == ModerationSweep::default() => return,
        Ok(Ok(ModerationSweep {
            expired,
            unparsable,
        })) => {
            tracing::info!(message = "moderation_retention", mode = ?mode, rows = expired, unparsable);
            return;
        }
        Ok(Err(err)) => db_class(&err),
        Err(_) => "timeout",
    };
    tracing::warn!(message = "moderation_retention_failed", mode = ?mode, cause);
}

/// Delete (execute) or preview (any drier mode) stale per-guild
/// game-activity aggregates, one bounded page per pass. Each pass visits at
/// most [`AGGREGATE_GUILDS_PER_PASS`] candidate guilds in stable keyset
/// order, resuming after [`AGGREGATE_EXPIRY_CURSOR`], and deletes at most
/// [`AGGREGATE_ROWS_PER_GUILD_PER_PASS`] rows per visited guild. Consecutive
/// passes advance past already visited guilds — in dry-run mode too, where
/// nothing is deleted — and an oversized guild drains across passes with its
/// remaining rows retained. Deletes stay one guild scope at a time, each with
/// `lock_timeout = '5s'` / `statement_timeout = '15s'`, so one guild's
/// bounded failure (including a lock held by a stuck session) retains its rows
/// for a later retry while the pass moves on to the later guilds instead of
/// starving them; any failure still returns [`ErrorClass::Database`] for a
/// bounded retry, and no cancelled blocked delete pins a pooled connection.
/// The cursor is written per guild immediately before that guild's delete, so
/// a failed or cancelled pass still advances past the last attempted guild
/// instead of re-blocking on the same first guild forever: the next pass
/// resumes after it and reaches the later guilds on the same page, even for
/// a single-page fleet. The sweep carries
/// `guilds_visited`/`guilds_deferred` counts (no per-guild labels), so a
/// partial pass is distinguishable from a complete one; `stale_rows` covers
/// only the visited page. `guilds_deferred` counts eligible guilds sorting
/// after the visited page, not all pending stale guilds, so zero means this
/// pass reached the end of the eligible list. Dry-run totals are a
/// same-predicate upper bound for the visited page (execute deletes at most
/// [`AGGREGATE_ROWS_PER_GUILD_PER_PASS`] rows per guild), not an exact
/// future-delete promise under concurrent writes. Production throughput is at
/// most `GUILDS_PER_PASS x ROWS_PER_GUILD` rows per 15-minute tick; backlog
/// lag is observable via `guilds_deferred`/`stale_rows`, never via
/// per-guild labels. Expiry is idempotent and the horizon parser only yields
/// values inside `1..=MAX_AGGREGATE_RETENTION_DAYS`, so a misconfigured
/// setting falls back to the safe default instead of widening into a wipe.
async fn expire_stale_game_aggregates(
    pool: &PgPool,
    mode: RetentionMode,
) -> Result<(), ErrorClass> {
    let horizon = game_activity_store::aggregate_retention_days_from_setting(
        std::env::var(game_activity_store::AGGREGATE_RETENTION_DAYS_SETTING)
            .ok()
            .as_deref(),
    );
    let resume_after = expiry_cursor_get(pool);
    let mut page = match game_activity_store::list_aggregate_guild_page(
        pool,
        horizon,
        resume_after.as_deref(),
        AGGREGATE_GUILDS_PER_PASS,
    )
    .await
    {
        Ok(page) => page,
        Err(err) => {
            tracing::warn!(
                message = "game_activity_aggregate_expiry_failed",
                horizon_days = horizon,
                mode = ?mode,
                reason = aggregate_db_class(&err),
                "aggregate expiry listing failed, retryable",
            );
            return Err(ErrorClass::Database);
        }
    };
    if page.is_empty() && resume_after.is_some() {
        page = match game_activity_store::list_aggregate_guild_page(
            pool,
            horizon,
            None,
            AGGREGATE_GUILDS_PER_PASS,
        )
        .await
        {
            Ok(page) => page,
            Err(err) => {
                tracing::warn!(
                    message = "game_activity_aggregate_expiry_failed",
                    horizon_days = horizon,
                    mode = ?mode,
                    reason = aggregate_db_class(&err),
                    "aggregate expiry listing failed, retryable",
                );
                return Err(ErrorClass::Database);
            }
        };
    }
    let (last_visited, deferred) = match page.last() {
        Some((last, _)) => {
            let last = last.clone();
            let deferred = match game_activity_store::count_stale_aggregate_guilds_after(
                pool,
                horizon,
                Some(&last),
            )
            .await
            {
                Ok(deferred) => deferred,
                Err(err) => {
                    tracing::warn!(
                        message = "game_activity_aggregate_expiry_failed",
                        horizon_days = horizon,
                        mode = ?mode,
                        reason = aggregate_db_class(&err),
                        "aggregate expiry deferred-count failed, retryable",
                    );
                    return Err(ErrorClass::Database);
                }
            };
            (Some(last), deferred)
        }
        None => (None, 0),
    };
    // Advance per guild BEFORE that guild's delete, and bound each delete
    // with `lock_timeout`/`statement_timeout` (see the store batch): a row
    // lock held by a stuck session fails that guild fast as an isolated
    // retryable error instead of blocking the pass until the supervisor
    // cancels it and pins its pooled connection. The cursor always points at
    // the last attempted guild, so the next pass resumes after it and reaches
    // the later guilds on the same page, even when the whole fleet fits on
    // one page. Failed rows stay in the table, so a later cycle retries them;
    // nothing is ever marked expired except by an actual delete.
    let mut stale = 0u64;
    let mut failed = false;
    if mode == RetentionMode::Execute {
        for (guild_id, _) in &page {
            expiry_cursor_set(pool, guild_id);
            match game_activity_store::expire_stale_guild_aggregates_batch(
                pool,
                guild_id,
                horizon,
                AGGREGATE_ROWS_PER_GUILD_PER_PASS,
            )
            .await
            {
                Ok(deleted) => stale = stale.saturating_add(deleted),
                Err(err) => {
                    tracing::warn!(
                        message = "game_activity_aggregate_expiry_failed",
                        guild_id = guild_id.as_str(),
                        horizon_days = horizon,
                        mode = ?mode,
                        reason = aggregate_db_class(&err),
                        "aggregate expiry delete failed, retryable",
                    );
                    failed = true;
                }
            }
        }
    } else {
        if let Some(ref last_visited) = last_visited {
            expiry_cursor_set(pool, last_visited);
        }
        stale = page.iter().map(|(_, count)| *count).sum();
    }
    tracing::info!(
        message = "game_activity_aggregate_expiry",
        stale_rows = stale,
        horizon_days = horizon,
        mode = ?mode,
        guilds_visited = page.len(),
        guilds_deferred = deferred,
        "sweep",
    );
    if failed {
        return Err(ErrorClass::Database);
    }
    Ok(())
}

/// Sweep the global hourly heat table without a page or cursor. Keep a
/// successful zero-row sweep distinct from a parked or failed attempt.
async fn expire_stale_voice_heat(pool: &PgPool, mode: RetentionMode) -> Result<(), ErrorClass> {
    let horizon = voice_heat_store::VOICE_HEAT_RETENTION_DAYS;
    match sweep_voice_heat(pool, mode, horizon).await {
        Ok(Some(stale)) => tracing::info!(
            message = "voice_heat_expiry",
            stale_rows = stale,
            horizon_days = horizon,
            mode = ?mode,
            "sweep",
        ),
        Ok(None) => tracing::info!(
            message = "voice_heat_expiry_parked",
            horizon_days = horizon,
            mode = ?mode,
            reason = "no_table_access",
            "voice-heat expiry not attempted",
        ),
        Err(err) => {
            let (class, reason) = voice_heat_error_class(&err);
            tracing::warn!(
                message = "voice_heat_expiry_failed",
                horizon_days = horizon,
                mode = ?mode,
                reason,
                "voice-heat expiry failed",
            );
            return Err(class);
        }
    }
    Ok(())
}

async fn sweep_voice_heat(
    pool: &PgPool,
    mode: RetentionMode,
    horizon: i32,
) -> Result<Option<u64>, VoiceHeatStoreError> {
    let mut conn = pool.acquire().await?;
    // The dormant table is deliberately migrator-only. Do not attempt heat
    // SQL on a pool with neither privilege, or treat an attempted failure as
    // parked. Partial grants and probe errors are not silently swallowed.
    let has_access: bool = sqlx::query_scalar(
        "SELECT has_table_privilege('public.voice_heat_hours', 'SELECT, DELETE')",
    )
    .fetch_one(&mut *conn)
    .await?;
    if !has_access {
        return Ok(None);
    }
    let stale = match mode {
        RetentionMode::DryRun => {
            voice_heat_store::count_stale_voice_heat(&mut *conn, horizon).await?
        }
        RetentionMode::Execute => voice_heat_store::prune_voice_heat(&mut *conn, horizon).await?,
    };
    Ok(Some(stale))
}

/// SQLx errors can carry statement detail; log only a fixed reason token.
fn voice_heat_error_class(err: &VoiceHeatStoreError) -> (ErrorClass, &'static str) {
    match err {
        VoiceHeatStoreError::InvalidHorizon => (ErrorClass::Configuration, "invalid_horizon"),
        VoiceHeatStoreError::Db(inner) => (ErrorClass::Database, db_class(inner)),
    }
}

/// Classify an aggregate-expiry store failure without its internals: the raw
/// `sqlx::Error` text can carry statement detail, so the failure line carries
/// only the fixed [`db_class`] token under the house `reason` field.
fn aggregate_db_class(err: &game_activity_store::GameActivityStoreError) -> &'static str {
    match err {
        game_activity_store::GameActivityStoreError::Db(inner) => db_class(inner),
    }
}
