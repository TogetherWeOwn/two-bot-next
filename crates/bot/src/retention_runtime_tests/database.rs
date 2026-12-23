#![cfg(test)]

use super::*;
use serde_json::Value;
use sqlx::PgPool;
use tokio::sync::{mpsc, Mutex};
use two_bot_cutover::retention::{handle_guild_delete, request_user_deletion, V12Cutover};
use two_bot_testsupport::TestDatabase;

pub(crate) static RUNTIME_LOCK: Mutex<()> = Mutex::const_new(());
pub(super) const GUILD: &str = "111111111111111111";
const DEPARTED: &str = "222222222222222222";
const MEMBER: &str = "333333333333333333";

pub(super) async fn database() -> Option<TestDatabase> {
    let url = match std::env::var("TWO_TEST_DATABASE_URL") {
        Ok(url) => url,
        Err(_) => {
            assert_ne!(
                std::env::var("GITHUB_ACTIONS").as_deref(),
                Ok("true"),
                "CI must configure retention runtime fixtures"
            );
            eprintln!("SKIP retention runtime database fixture: TWO_TEST_DATABASE_URL not set");
            return None;
        }
    };
    Some(
        TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("create guarded retention fixture"),
    )
}

pub(super) async fn snapshot(pool: &PgPool) -> Vec<Value> {
    let mut rows = Vec::new();
    for table in [
        "presence_probe",
        "events",
        "operational_audit_log",
        "members",
        "member_levels",
        "member_ranks",
        "retention_guild_purge_queue",
        "retention_deletion_requests",
        "internal_idempotency",
        "event_voice_sessions",
    ] {
        let sql = format!("SELECT COALESCE(jsonb_agg(to_jsonb(r) ORDER BY to_jsonb(r)::text), '[]'::jsonb) FROM {table} r");
        rows.push(
            sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
                .fetch_one(pool)
                .await
                .unwrap(),
        );
    }
    rows
}

pub(super) async fn seed(pool: &PgPool) -> String {
    sqlx::query("INSERT INTO presence_probe (guild_id, observed_at, approximate_presence_count) VALUES ($1, to_char(now() - interval '31 days', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), 12)")
        .bind(GUILD).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO events (event_type, member_id, guild_id, occurred_at, source, metadata, idempotency_key) VALUES ('voice_session_ended', $2, $1, now() - interval '31 days', 'fixture', '{}', 'retention-runtime-voice')")
        .bind(GUILD).bind(MEMBER).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO operational_audit_log (entry_id, event_kind, guild_id, occurred_at, actor_id, target_id, metadata_json, created_at) VALUES ('retention-runtime-audit', 'fixture', $1, now() - interval '46 days', $2, $2, '{}', now())")
        .bind(GUILD).bind(MEMBER).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO members (guild_id, member_id) VALUES ($1, $3), ($2, $3)")
        .bind(GUILD)
        .bind(DEPARTED)
        .bind(MEMBER)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO member_levels (guild_id, member_id, xp, message_xp, updated_at) VALUES ($1, $2, 150, 150, now() - interval '60 days')")
        .bind(DEPARTED).bind(MEMBER).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO member_ranks (guild_id, member_id, updated_at) VALUES ($1, $2, now() - interval '60 days')")
        .bind(DEPARTED).bind(MEMBER).execute(pool).await.unwrap();
    handle_guild_delete(pool, DEPARTED, None).await.unwrap();
    request_user_deletion(pool, GUILD, MEMBER).await.unwrap()
}

async fn seed_expired_attendance(pool: &PgPool) {
    sqlx::query(
        "INSERT INTO event_voice_sessions (guild_id, member_id, channel_id, joined_at)
         VALUES ($1, $2, '444444444444444444', now() - interval '91 days')",
    )
    .bind(GUILD)
    .bind(MEMBER)
    .execute(pool)
    .await
    .unwrap();
}

/// Run the REAL retention action through the production spawn/cancel/join owner.
/// The wrapper only forwards completion to HTTP shutdown; it does not fake the
/// report, call cutover directly, or introduce its own scheduler.
async fn tick(pool: &PgPool, mode: RetentionMode) -> (Result<(), ErrorClass>, String) {
    tick_with_cutover(pool, mode, V12Cutover::default()).await
}

/// A run beside a gateway that has not connected.
async fn tick_unconfirmed(pool: &PgPool, mode: RetentionMode) -> (Result<(), ErrorClass>, String) {
    let job = crate::retention_jobs::job_with_cutover(
        pool.clone(),
        mode,
        V12Cutover::default(),
        Arc::default(),
    );
    tick_job(job).await
}

async fn tick_with_cutover(
    pool: &PgPool,
    mode: RetentionMode,
    cutover: V12Cutover,
) -> (Result<(), ErrorClass>, String) {
    let membership = Arc::new(Membership::outside_every_server());
    let job = crate::retention_jobs::job_with_cutover(pool.clone(), mode, cutover, membership);
    tick_job(job).await
}

async fn tick_job(mut registered: crate::jobs::Job) -> (Result<(), ErrorClass>, String) {
    let capture = crate::tracing_capture::global();
    let offset = capture.text().len();
    registered.startup_jitter = Duration::ZERO;
    let actual = registered.action.clone();
    let (tx, mut rx) = mpsc::unbounded_channel();
    registered.action = Arc::new(move || {
        let (actual, tx) = (actual.clone(), tx.clone());
        Box::pin(async move {
            let result = actual().await;
            tx.send(result).unwrap();
            result
        })
    });
    let status = jobs::statuses(&[registered.name], false);
    let (stop, _) = watch::channel(false);
    let outcome = Arc::new(Mutex::new(None));
    let observed = outcome.clone();
    tokio::time::timeout(
        Duration::from_secs(30),
        website_jobs::serve_jobs(vec![registered], status, stop, async move {
            *observed.lock().await = Some(rx.recv().await.expect("supervised retention attempt"));
            Ok(())
        }),
    )
    .await
    .expect("retention attempt must complete within fixture deadline")
    .unwrap();
    let result = outcome.lock().await.take().unwrap();
    (result, capture.text()[offset..].to_owned())
}

fn report_line(logs: &str) -> &str {
    let reports: Vec<_> = logs
        .lines()
        .filter(|line| {
            line.contains("message=retention_run") || line.contains("message=\"retention_run\"")
        })
        .collect();
    assert_eq!(
        reports.len(),
        1,
        "one runtime report per completed attempt: {logs}"
    );
    reports[0]
}

fn field(line: &str, name: &str, expected: u64) {
    let needle = format!("{name}={expected}");
    assert!(
        line.split_whitespace().any(|part| part == needle),
        "missing exact report field {needle}: {line}"
    );
}

fn expiry_line(logs: &str) -> &str {
    let events: Vec<_> = logs
        .lines()
        .filter(|line| line.contains("game_activity_aggregate_expiry"))
        .collect();
    assert_eq!(
        events.len(),
        1,
        "one aggregate expiry event per sweep with stale rows: {logs}"
    );
    events[0]
}

#[tokio::test]
async fn game_aggregate_expiry_counts_in_dry_run_and_deletes_in_execute() {
    let _serial = RUNTIME_LOCK.lock().await;
    let Some(db) = database().await else { return };
    let pool = db.pool();
    const AGGREGATE_GUILD: &str = "444444444444444444";
    sqlx::query("INSERT INTO game_activity_guild_aggregates (guild_id, game, total_play_ms, in_voice_ms, session_count) VALUES ($1, 'Apex', 600000, 0, 2), ($1, 'Valorant', 600000, 0, 1)")
        .bind(AGGREGATE_GUILD).execute(pool).await.unwrap();
    sqlx::query("UPDATE game_activity_guild_aggregates SET updated_at = now() - make_interval(days => 100) WHERE guild_id = $1 AND game = 'Apex'")
        .bind(AGGREGATE_GUILD).execute(pool).await.unwrap();
    let (result, logs) = tick(pool, mode_from_setting(None).unwrap().unwrap()).await;
    result.unwrap();
    let preview = expiry_line(&logs);
    field(preview, "stale_rows", 1);
    field(preview, "horizon_days", 90);
    assert!(
        preview.contains("mode=DryRun") || preview.contains("mode=\"DryRun\""),
        "dry run must tag its preview: {preview}"
    );
    let kept: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM game_activity_guild_aggregates WHERE guild_id = $1",
    )
    .bind(AGGREGATE_GUILD)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(kept, 2, "dry run deletes nothing");
    let (result, logs) = tick(pool, RetentionMode::Execute).await;
    result.unwrap();
    let swept = expiry_line(&logs);
    field(swept, "stale_rows", 1);
    assert!(
        swept.contains("mode=Execute") || swept.contains("mode=\"Execute\""),
        "execute must tag its sweep: {swept}"
    );
    let games: Vec<String> = sqlx::query_scalar(
        "SELECT game FROM game_activity_guild_aggregates WHERE guild_id = $1 ORDER BY game ASC",
    )
    .bind(AGGREGATE_GUILD)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(games, vec!["Valorant".to_owned()]);
    db.close().await.unwrap();
}

fn field_str(line: &str, name: &str, expected: &str) {
    let plain = format!("{name}={expected}");
    let quoted = format!("{name}=\"{expected}\"");
    assert!(
        line.split_whitespace()
            .any(|part| part == plain || part == quoted),
        "missing exact report field {plain}: {line}"
    );
}

fn expiry_failure_line(logs: &str) -> &str {
    let failures: Vec<_> = logs
        .lines()
        .filter(|line| line.contains("game_activity_aggregate_expiry_failed"))
        .collect();
    assert_eq!(
        failures.len(),
        1,
        "one aggregate expiry failure event per failed tick: {logs}"
    );
    failures[0]
}

/// The classified token for an injected database error (`RAISE EXCEPTION`
/// or a missing table both classify as `database`) under the house `reason`
/// field. The raw database error text itself must never appear in the log
/// line.
fn assert_classified_db_error(line: &str) {
    let classified = ["reason=database", "reason=\"database\""];
    assert!(
        line.split_whitespace()
            .any(|part| classified.contains(&part)),
        "failure line must carry reason=database, not discard it: {line}"
    );
}

/// A tick whose aggregate expiry failed must not leave behind the plain
/// success line: the committed report still prints once, with distinct text
/// (`retention run committed; aggregate expiry failed`), so the counters are
/// never dropped.
fn assert_no_completed_line(logs: &str) {
    assert!(
        !logs
            .lines()
            .any(|line| line.trim_end().ends_with("retention run completed")),
        "failed tick must not log a plain completed line: {logs}"
    );
}

#[tokio::test]
async fn game_aggregate_expiry_denied_delete_identifies_guild_horizon_mode_and_cause() {
    let _serial = RUNTIME_LOCK.lock().await;
    let Some(db) = database().await else { return };
    let pool = db.pool();
    const DENIED_GUILD: &str = "555555555555555555";
    seed_expired_attendance(pool).await;
    sqlx::query("INSERT INTO game_activity_guild_aggregates (guild_id, game, total_play_ms, in_voice_ms, session_count) VALUES ($1, 'Apex', 600000, 0, 2)")
        .bind(DENIED_GUILD).execute(pool).await.unwrap();
    sqlx::query("UPDATE game_activity_guild_aggregates SET updated_at = now() - make_interval(days => 100) WHERE guild_id = $1")
        .bind(DENIED_GUILD).execute(pool).await.unwrap();
    sqlx::raw_sql("CREATE FUNCTION aggregate_expiry_refuse() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'synthetic aggregate expiry refusal'; END $$; CREATE TRIGGER aggregate_expiry_refuse BEFORE DELETE ON game_activity_guild_aggregates FOR EACH ROW EXECUTE FUNCTION aggregate_expiry_refuse();").execute(pool).await.unwrap();
    let (result, logs) = tick(pool, RetentionMode::Execute).await;
    assert_eq!(
        result,
        Err(ErrorClass::Database),
        "a denied aggregate delete stays a retryable database failure: {logs}"
    );
    let failure = expiry_failure_line(&logs);
    assert!(
        failure.starts_with("WARN ") || failure.starts_with("ERROR "),
        "expiry failure must log above info level: {failure}"
    );
    field_str(failure, "guild_id", DENIED_GUILD);
    field(failure, "horizon_days", 90);
    assert!(
        failure.contains("mode=Execute") || failure.contains("mode=\"Execute\""),
        "failure line must tag the mode that attempted the delete: {failure}"
    );
    assert_classified_db_error(failure);
    assert!(
        !failure.contains("synthetic aggregate expiry refusal"),
        "failure line must classify the database error, never log it raw: {failure}"
    );
    assert_no_completed_line(&logs);
    let committed = report_line(&logs);
    field(committed, "attendance_raw_deleted", 1);
    assert!(
        committed.contains("mode=Execute") || committed.contains("mode=\"Execute\""),
        "committed report must tag the mode on a failed expiry: {committed}"
    );
    assert!(
        committed.contains("aggregate expiry failed"),
        "committed report must use distinct text, not the plain success line: {committed}"
    );
    let kept: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM game_activity_guild_aggregates WHERE guild_id = $1",
    )
    .bind(DENIED_GUILD)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(kept, 1, "a denied delete removes nothing");
    sqlx::raw_sql("DROP TRIGGER aggregate_expiry_refuse ON game_activity_guild_aggregates; DROP FUNCTION aggregate_expiry_refuse();").execute(pool).await.unwrap();
    let (result, logs) = tick(pool, RetentionMode::Execute).await;
    result.unwrap();
    field(expiry_line(&logs), "stale_rows", 1);
    let kept: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM game_activity_guild_aggregates WHERE guild_id = $1",
    )
    .bind(DENIED_GUILD)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(kept, 0, "the settled tick deletes the stale row");
    db.close().await.unwrap();
}

#[tokio::test]
async fn dry_run_reports_candidates_and_preserves_raw_queue_requests_and_receipts() {
    let _serial = RUNTIME_LOCK.lock().await;
    let Some(db) = database().await else { return };
    seed(db.pool()).await;
    seed_expired_attendance(db.pool()).await;
    let before = snapshot(db.pool()).await;
    let (result, logs) = tick(db.pool(), mode_from_setting(None).unwrap().unwrap()).await;
    result.unwrap();
    let report = report_line(&logs);
    assert!(report.starts_with("INFO "));
    field(report, "presence_raw_deleted", 1);
    field(report, "voice_raw_deleted", 1);
    field(report, "attendance_raw_deleted", 1);
    field(report, "audit_cache_deleted", 1);
    field(report, "guild_rows_purged", 3);
    field(report, "deletions_completed", 1);
    field(report, "guild_purges_failed", 0);
    field(report, "deletions_deferred", 0);
    field(report, "deletions_overdue", 0);
    assert!(report.contains("mode=DryRun") || report.contains("mode=\"DryRun\""));
    assert_eq!(
        snapshot(db.pool()).await,
        before,
        "dry-run must be byte-identical, including receipt and queue timestamps"
    );
    let (result, logs) = tick(db.pool(), RetentionMode::Execute).await;
    result.unwrap();
    let report = report_line(&logs);
    assert!(report.starts_with("INFO "));
    field_str(report, "mode", "Execute");
    field(report, "attendance_raw_deleted", 1);
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM event_voice_sessions")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(remaining, 0);
    db.close().await.unwrap();
}

#[tokio::test]
async fn runtime_surfaces_deferred_overdue_and_completes_after_replay_fence_settles() {
    let _serial = RUNTIME_LOCK.lock().await;
    let Some(db) = database().await else { return };
    let pool = db.pool();
    sqlx::query("INSERT INTO members (guild_id, member_id) VALUES ($1, $2)")
        .bind(GUILD)
        .bind(MEMBER)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO internal_idempotency (caller_hash, key_hash, action, payload_hash, state, guild_id, actor_id, target_id) VALUES (repeat('a', 64), repeat('b', 64), 'role.assign', repeat('c', 64), 'unknown', $1, $2, $2)")
        .bind(GUILD).bind(MEMBER).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO automod_processed_messages VALUES ($1, '1', '2', 'invalid-date')")
        .bind(GUILD)
        .execute(pool)
        .await
        .unwrap();
    let id = request_user_deletion(pool, GUILD, MEMBER).await.unwrap();
    // An earlier run has noted the missed deadline.
    sqlx::query("UPDATE retention_deletion_requests SET requested_at = now() - interval '73 hours', deadline_state = 'missed' WHERE request_id = $1").bind(&id).execute(pool).await.unwrap();
    let cutover = V12Cutover::from_setting(Some("2020-01-01T00:00:00Z"));
    for _ in 0..2 {
        let before = snapshot(pool).await;
        let (result, logs) = tick_with_cutover(pool, RetentionMode::Execute, cutover).await;
        result.unwrap();
        assert!(
            !logs.contains("moderation_retention_failed"),
            "a malformed timestamp is skipped, not a sweep failure"
        );
        assert!(logs.contains("moderation_retention") && logs.contains("unparsable=1"));
        let report = report_line(&logs);
        assert!(
            report.starts_with("WARN "),
            "partial Ok must not be a silent success: {report}"
        );
        field(report, "deletions_deferred", 1);
        field(report, "deletions_overdue", 1);
        assert_eq!(backlog_gauges(), ["0", "0", "1"]);
        field(report, "deletions_completed", 0);
        assert_eq!(
            snapshot(pool).await,
            before,
            "unresolved fence must preserve pending work and no receipt"
        );
    }
    sqlx::query("UPDATE internal_idempotency SET state = 'completed', response_code = 'no_effect', http_status = 502 WHERE guild_id = $1").bind(GUILD).execute(pool).await.unwrap();
    let (result, logs) = tick_with_cutover(pool, RetentionMode::Execute, cutover).await;
    result.unwrap();
    field(report_line(&logs), "deletions_completed", 1);
    field(report_line(&logs), "deletions_deferred", 0);
    let receipt: (String, Option<String>, bool) = sqlx::query_as("SELECT status, receipt_id, completed_at IS NOT NULL FROM retention_deletion_requests WHERE request_id = $1").bind(&id).fetch_one(pool).await.unwrap();
    assert_eq!(receipt.0, "completed");
    assert!(receipt.1.is_some());
    assert!(receipt.2);
    let members: i64 = sqlx::query_scalar("SELECT count(*) FROM members WHERE guild_id = $1")
        .bind(GUILD)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(members, 0);
    db.close().await.unwrap();
}

#[tokio::test]
async fn runtime_surfaces_failed_guild_purge_and_retries_the_queued_work() {
    let _serial = RUNTIME_LOCK.lock().await;
    let Some(db) = database().await else { return };
    let pool = db.pool();
    sqlx::query("INSERT INTO members (guild_id, member_id) VALUES ($1, $2)")
        .bind(DEPARTED)
        .bind(MEMBER)
        .execute(pool)
        .await
        .unwrap();
    handle_guild_delete(pool, DEPARTED, None).await.unwrap();
    sqlx::raw_sql("CREATE FUNCTION retention_runtime_refuse() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'synthetic retention refusal'; END $$; CREATE TRIGGER retention_runtime_refuse BEFORE DELETE ON members FOR EACH ROW EXECUTE FUNCTION retention_runtime_refuse();").execute(pool).await.unwrap();
    let before = snapshot(pool).await;
    for _ in 0..2 {
        let (_, logs) = tick(pool, RetentionMode::Execute).await;
        let report = report_line(&logs);
        assert!(report.starts_with("WARN "));
        field(report, "guild_purges_failed", 1);
        field(report, "guild_rows_purged", 0);
        assert_eq!(
            snapshot(pool).await,
            before,
            "failed purge remains queued with intact data"
        );
    }
    sqlx::raw_sql("DROP TRIGGER retention_runtime_refuse ON members; DROP FUNCTION retention_runtime_refuse();").execute(pool).await.unwrap();
    let (result, logs) = tick(pool, RetentionMode::Execute).await;
    result.unwrap();
    field(report_line(&logs), "guild_purges_failed", 0);
    field(report_line(&logs), "guild_rows_purged", 1);
    let pending: i64 = sqlx::query_scalar("SELECT count(*) FROM retention_guild_purge_queue")
        .fetch_one(pool)
        .await
        .unwrap();
    let members: i64 = sqlx::query_scalar("SELECT count(*) FROM members")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!((pending, members), (0, 0));
    db.close().await.unwrap();
}

#[tokio::test]
async fn runtime_reports_a_purge_that_a_rejoin_cancelled_during_the_run() {
    let _serial = RUNTIME_LOCK.lock().await;
    let Some(db) = database().await else { return };
    let pool = db.pool();
    seed(pool).await;
    let mut held = pool.begin().await.unwrap();
    sqlx::query("SELECT guild_id FROM members WHERE guild_id = $1 FOR UPDATE")
        .bind(DEPARTED)
        .fetch_one(&mut *held)
        .await
        .unwrap();
    let rejoin = async {
        tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                let parked: bool = sqlx::query_scalar("SELECT EXISTS (SELECT FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock' AND starts_with(query, 'DELETE FROM members'))")
                    .fetch_one(pool)
                    .await
                    .unwrap();
                if parked {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the pass must reach the held row");
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            two_bot_cutover::retention::cancel_guild_purge(pool, DEPARTED, None),
        )
        .await;
        held.rollback().await.unwrap();
    };
    let ((result, logs), ()) = tokio::join!(tick(pool, RetentionMode::Execute), rejoin);
    result.unwrap();
    let report = report_line(&logs);
    field(report, "guild_rows_purged", 0);
    field(report, "guild_purges_fenced", 1);
    field(report, "guild_purges_failed", 0);
    field(report, "guild_purges_deferred", 0);
    db.close().await.unwrap();
}

/// Held purges, overdue purges and overdue requests, as the alert rules read them.
fn backlog_gauges() -> [String; 3] {
    let text = two_bot_core::metrics::global().render(None);
    [
        "guild_purges_unconfirmed",
        "guild_purges_overdue",
        "deletions_overdue",
    ]
    .map(|count| {
        let gauge = format!("two_bot_retention_{count} ");
        let value = text.lines().find_map(|line| line.strip_prefix(&gauge));
        value.expect("a run reports the gauge").to_owned()
    })
}

/// Without the gateway nothing shows that the bot is out of a server. Its purge
/// waits past the deadline, keeps its original time and says so in every run.
#[tokio::test]
async fn runtime_keeps_an_unconfirmed_purge_queued_and_reports_the_missed_deadline() {
    let _serial = RUNTIME_LOCK.lock().await;
    let Some(db) = database().await else { return };
    let pool = db.pool();
    seed(pool).await;
    const REMOVED: &str = "SELECT enqueued_at::text FROM retention_guild_purge_queue";
    sqlx::query("UPDATE retention_guild_purge_queue SET enqueued_at = now() - interval '73 hours'")
        .execute(pool)
        .await
        .unwrap();
    let removed: String = sqlx::query_scalar(REMOVED).fetch_one(pool).await.unwrap();
    for (mode, deleted) in [(RetentionMode::DryRun, 0), (RetentionMode::Execute, 1)] {
        let (result, logs) = tick_unconfirmed(pool, mode).await;
        result.unwrap();
        assert!(logs.lines().any(|line| line.starts_with("WARN ")
            && line.contains(DEPARTED)
            && line.contains("the bot may be in this server")));
        let report = report_line(&logs);
        assert!(report.starts_with("WARN "));
        field(report, "guild_purges_unconfirmed", 1);
        field(report, "guild_purges_overdue", 1);
        assert_eq!(backlog_gauges(), ["1", "1", "0"]);
        field(report, "guild_rows_purged", 0);
        field(report, "guild_purges_failed", 0);
        field(report, "guild_purges_deferred", 0);
        field(report, "guild_purges_fenced", 0);
        field(report, "deletions_completed", 1);
        field(report, "presence_raw_deleted", 1);
        let expired: i64 = sqlx::query_scalar("SELECT 1 - count(*) FROM presence_probe")
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(expired, deleted);
        let still: String = sqlx::query_scalar(REMOVED).fetch_one(pool).await.unwrap();
        assert_eq!(still, removed);
    }
    let (result, logs) = tick(pool, RetentionMode::Execute).await;
    result.unwrap();
    let report = report_line(&logs);
    field(report, "guild_purges_unconfirmed", 0);
    field(report, "guild_rows_purged", 3);
    assert_eq!(backlog_gauges(), ["0", "1", "0"], "purged, but too late");
    tick(pool, RetentionMode::Execute).await.0.unwrap();
    assert_eq!(backlog_gauges(), ["0", "0", "0"]);
    db.close().await.unwrap();
}

/// A run can come before READY or while the connection is down. The purge that it holds may
/// be due before the next cadence, so a run has to follow soon after the bot can tell.
#[tokio::test]
async fn a_run_follows_soon_once_the_bot_can_tell_that_it_is_out() {
    let _serial = RUNTIME_LOCK.lock().await;
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let membership = Arc::new(Membership::default());
    let job = crate::retention_jobs::job_with_cutover(
        pool.clone(),
        RetentionMode::Execute,
        V12Cutover::default(),
        Arc::clone(&membership),
    );
    let next = || {
        job.cadence_source
            .as_ref()
            .map_or(job.cadence, |live| live())
    };
    let queued = async || {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM retention_guild_purge_queue")
            .fetch_one(pool)
            .await
            .unwrap()
    };
    for when in ["before READY", "without a connection"] {
        handle_guild_delete(pool, DEPARTED, None).await.unwrap();
        (job.action)().await.unwrap();
        assert_eq!(queued().await, 1, "{when}");
        assert_eq!(next(), job.cadence, "{when}: no run can help yet");
        membership.ready_without_servers();
        assert!(next() <= Duration::from_secs(60), "{when}: it can now");
        (job.action)().await.unwrap();
        assert_eq!(queued().await, 0, "{when}");
        assert_eq!(next(), job.cadence, "{when}: nothing waits");
        membership.disconnected();
    }
    db.close().await.unwrap();
}

/// The database keeps no trace of an alert that it cannot store. The gauge does, also
/// when the next run finds nothing wrong, until a run stores it.
#[tokio::test]
async fn runtime_reports_an_alert_that_it_could_not_store() {
    use RetentionMode::{DryRun, Execute};
    let _serial = RUNTIME_LOCK.lock().await;
    let Some(db) = database().await else { return };
    let pool = db.pool();
    seed(pool).await;
    let sql = async |sql| sqlx::raw_sql(sql).execute(pool).await.unwrap();
    let unrecorded = || {
        let text = two_bot_core::metrics::global().render(None);
        let gauge = |line: &str| {
            line.strip_prefix("two_bot_retention_alert_unrecorded ")?
                .parse()
                .ok()
        };
        text.lines().find_map(gauge)
    };
    let alerts = async || -> Vec<(i64, i64)> {
        sqlx::query_as(
            "SELECT guild_purges_unconfirmed, guild_purges_overdue FROM retention_alerts",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    };
    sql("ALTER TABLE retention_alerts RENAME TO missing").await;
    let (result, logs) = tick_unconfirmed(pool, RetentionMode::Execute).await;
    result.unwrap();
    assert!(logs.contains("retention alert not recorded"));
    assert_eq!(
        (backlog_gauges(), unrecorded()),
        (["1", "0", "0"].map(String::from), Some(1))
    );

    sql("DELETE FROM retention_guild_purge_queue").await;
    for mode in [Execute, DryRun] {
        tick(pool, mode).await.0.unwrap();
        assert_eq!(
            (backlog_gauges(), unrecorded()),
            (["0", "0", "0"].map(String::from), Some(1))
        );
    }
    sql("ALTER TABLE missing RENAME TO retention_alerts").await;
    for mode in [Execute, Execute, DryRun] {
        tick(pool, mode).await.0.unwrap();
        assert_eq!((alerts().await, unrecorded()), (vec![(1, 0)], Some(0)));
    }

    // The job's timeout stops a run that waits for the table.
    let mut lock = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE retention_purge_checks")
        .execute(&mut *lock)
        .await
        .unwrap();
    let job = crate::retention_jobs::job(pool.clone(), RetentionMode::Execute, Arc::default());
    let run = tokio::time::timeout(Duration::from_millis(300), (job.action)());
    run.await.unwrap_err();
    assert_eq!(unrecorded(), Some(1));
    lock.rollback().await.unwrap();
    tick(pool, RetentionMode::Execute).await.0.unwrap();
    assert_eq!(unrecorded(), Some(0));

    // The database is out of reach.
    let gone = PgPool::connect_lazy_with(pool.connect_options().as_ref().clone());
    gone.close().await;
    tick(&gone, RetentionMode::Execute).await.0.unwrap_err();
    assert_eq!(unrecorded(), Some(1));
    assert_eq!(alerts().await, [(1, 0)], "still one alert");
    db.close().await.unwrap();
}

/// A run has settled its alerts and still deletes old events. A late return that nothing
/// takes a word about is news that this run does not know, so its end must not hide it.
#[tokio::test]
async fn runtime_keeps_the_signal_of_a_return_that_is_newer_than_the_run() {
    let _serial = RUNTIME_LOCK.lock().await;
    let Some(db) = database().await else { return };
    let pool = db.pool();
    seed(pool).await;
    let sql = async |sql| sqlx::raw_sql(sql).execute(pool).await.unwrap();
    let signal = || {
        let text = two_bot_core::metrics::global().render(None);
        text.contains("two_bot_retention_alert_unrecorded 1")
    };
    sql("DELETE FROM retention_guild_purge_queue;
         INSERT INTO event_store (event_type, guild_id, user_id, event_time, dedup_key,
                                  presence_status, activity_type)
         VALUES ('PRESENCE_UPDATE', '999999999999999999', '888888888888888888',
                 now() - interval '31 days', 'raw-expiry-waits', 'online', 0);")
    .await;
    let mut raw_expiry_waits = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM event_store FOR UPDATE")
        .execute(&mut *raw_expiry_waits)
        .await
        .unwrap();
    let job = crate::retention_jobs::job(pool.clone(), RetentionMode::Execute, Arc::default());
    let returns = async {
        const WAITS: &str = "SELECT count(*) = 1 FROM pg_stat_activity
            WHERE datname = current_database() AND wait_event_type = 'Lock'";
        tokio::time::timeout(Duration::from_secs(20), async {
            while !sqlx::query_scalar::<_, bool>(WAITS)
                .fetch_one(pool)
                .await
                .unwrap()
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the run must reach the raw expiry");
        sql(
            "INSERT INTO retention_guild_purge_queue (guild_id, enqueued_at)
             VALUES ('777777777777777777', now() - interval '73 hours');
             CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS
                 'BEGIN RAISE EXCEPTION ''refused''; END';
             CREATE TRIGGER refuse BEFORE UPDATE ON retention_guild_purge_queue
                 FOR EACH ROW EXECUTE FUNCTION refuse();
             ALTER TABLE retention_purge_checks RENAME TO missing",
        )
        .await;
        let back = two_bot_cutover::retention::cancel_guild_purge(pool, "777777777777777777", None);
        assert!(!back.await.unwrap());
        assert!(signal());
        raw_expiry_waits.rollback().await.unwrap();
    };
    let (ended, ()) = tokio::join!((job.action)(), returns);
    ended.unwrap();
    assert!(signal(), "the run that began before the return hides it");
    sql("DROP TRIGGER refuse ON retention_guild_purge_queue;
         ALTER TABLE missing RENAME TO retention_purge_checks")
    .await;
    tick_unconfirmed(pool, RetentionMode::Execute)
        .await
        .0
        .unwrap();
    assert!(!signal(), "the next run has raised the alert");
    let alerts: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT guild_purges_unconfirmed, guild_purges_overdue FROM retention_alerts",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(alerts, [(1, 1)]);
    db.close().await.unwrap();
}

/// The purge and the request are settled before raw expiry starts, so its failure
/// must not hide what they reported.
#[tokio::test]
async fn runtime_reports_committed_work_when_raw_expiry_fails() {
    let _serial = RUNTIME_LOCK.lock().await;
    let Some(db) = database().await else { return };
    let pool = db.pool();
    seed(pool).await;
    sqlx::raw_sql(
        "UPDATE retention_guild_purge_queue SET enqueued_at = now() - interval '73 hours';
         UPDATE retention_deletion_requests SET requested_at = now() - interval '73 hours';
         INSERT INTO event_store (event_type, guild_id, user_id, event_time, dedup_key,
                                  presence_status, activity_type)
         VALUES ('PRESENCE_UPDATE', '999999999999999999', '888888888888888888',
                 now() - interval '31 days', 'raw-expiry-fails', 'online', 0);
         CREATE TABLE raw_expiry_wedge (id BIGINT PRIMARY KEY REFERENCES event_store(id));
         INSERT INTO raw_expiry_wedge SELECT id FROM event_store;",
    )
    .execute(pool)
    .await
    .unwrap();
    two_bot_core::metrics::global().set_retention_backlog(Default::default());
    let (result, logs) = tick_unconfirmed(pool, RetentionMode::Execute).await;
    assert_eq!(result, Err(ErrorClass::Database));
    assert!(logs.contains("retention_raw_expiry_failed"));
    assert_eq!(backlog_gauges(), ["1", "1", "1"]);
    db.close().await.unwrap();
}

/// Member deletions that ever missed their deadline or may have, as the alert rule reads it.
fn deletions_missed() -> Option<u64> {
    let text = two_bot_core::metrics::global().render(None);
    let gauge = |line: &str| {
        line.strip_prefix("two_bot_retention_deletions_missed ")?
            .parse()
            .ok()
    };
    text.lines().find_map(gauge)
}

/// The timeout or a crash can end a run between a late deletion and its report, and the
/// next run can be hours away. A second late request counts too, while the first is open.
#[tokio::test]
async fn runtime_reports_a_late_deletion_of_a_run_that_was_stopped() {
    let _serial = RUNTIME_LOCK.lock().await;
    let Some(db) = database().await else { return };
    let pool = db.pool();
    seed(pool).await;
    sqlx::raw_sql(
        "UPDATE retention_deletion_requests SET requested_at = now() - interval '73 hours';
         INSERT INTO event_store (event_type, guild_id, user_id, event_time, dedup_key,
                                  presence_status, activity_type)
         VALUES ('PRESENCE_UPDATE', '999999999999999999', '888888888888888888',
                 now() - interval '31 days', 'raw-expiry-waits', 'online', 0);",
    )
    .execute(pool)
    .await
    .unwrap();
    let mut raw_expiry_waits = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM event_store FOR UPDATE")
        .execute(&mut *raw_expiry_waits)
        .await
        .unwrap();
    two_bot_core::metrics::global().set_retention_backlog(Default::default());
    let job = crate::retention_jobs::job(pool.clone(), RetentionMode::Execute, Arc::default());
    let deleted = async {
        const DONE: &str = "SELECT status = 'completed' FROM retention_deletion_requests";
        while !sqlx::query_scalar::<_, bool>(DONE)
            .fetch_one(pool)
            .await
            .unwrap()
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::select! {
        ended = (job.action)() => panic!("the run was not stopped: {ended:?}"),
        () = deleted => {}
    }
    raw_expiry_waits.rollback().await.unwrap();
    assert_eq!(
        backlog_gauges(),
        ["0", "0", "0"],
        "it had no time to report"
    );
    const FIVE_HOURS_LATER: &str = "UPDATE retention_deletion_requests SET
         requested_at = requested_at - interval '5 hours',
         completed_at = completed_at - interval '5 hours'";
    sqlx::query(FIVE_HOURS_LATER).execute(pool).await.unwrap();
    tick(pool, RetentionMode::Execute).await.0.unwrap();
    assert_eq!(backlog_gauges(), ["0", "0", "0"], "nothing waits any more");
    assert_eq!(deletions_missed(), Some(1));

    // Two requests that a hold keeps open. The first is late, then both are.
    sqlx::query("CREATE TABLE retention_uncovered_fixture (guild_id TEXT, member_id TEXT)")
        .execute(pool)
        .await
        .unwrap();
    for guild in ["444444444444444444", "555555555555555555"] {
        request_user_deletion(pool, guild, MEMBER).await.unwrap();
        sqlx::query("UPDATE retention_deletion_requests SET requested_at = now() - interval '73 hours' WHERE guild_id = $1")
            .bind(guild)
            .execute(pool)
            .await
            .unwrap();
        let before = deletions_missed().unwrap();
        for _ in 0..2 {
            tick(pool, RetentionMode::Execute).await.0.unwrap();
            assert_eq!(deletions_missed(), Some(before + 1), "counted once");
        }
    }
    sqlx::query("DROP TABLE retention_uncovered_fixture")
        .execute(pool)
        .await
        .unwrap();
    for _ in 0..2 {
        tick(pool, RetentionMode::Execute).await.0.unwrap();
        assert_eq!(
            deletions_missed(),
            Some(3),
            "completed, and still on record"
        );
    }
    db.close().await.unwrap();
}

#[tokio::test]
async fn runtime_schema_gap_defers_deletions_and_guild_purges_and_retries_after_repair() {
    let _serial = RUNTIME_LOCK.lock().await;
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let id = seed(pool).await;
    seed_expired_attendance(pool).await;
    sqlx::query("CREATE TABLE retention_uncovered_fixture (guild_id TEXT, member_id TEXT)")
        .execute(pool)
        .await
        .unwrap();
    let (result, logs) = tick(pool, RetentionMode::Execute).await;
    result.unwrap();
    let report = report_line(&logs);
    assert!(
        report.starts_with("WARN "),
        "schema-gap deferral must not be a silent success: {report}"
    );
    field(report, "deletions_deferred", 1);
    field(report, "schema_gap_deferrals", 1);
    field(report, "deletions_completed", 0);
    field(report, "presence_raw_deleted", 1);
    field(report, "voice_raw_deleted", 1);
    field(report, "attendance_raw_deleted", 1);
    field(report, "audit_cache_deleted", 1);
    field(report, "guild_rows_purged", 0);
    field(report, "guild_purges_failed", 1);
    let pending: bool = sqlx::query_scalar("SELECT status = 'pending' AND receipt_id IS NULL FROM retention_deletion_requests WHERE request_id = $1").bind(&id).fetch_one(pool).await.unwrap();
    assert!(pending, "gapped request stays pending with no receipt");
    let presence_left: i64 = sqlx::query_scalar("SELECT count(*) FROM presence_probe")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(
        presence_left, 0,
        "time-window deletes must commit despite the schema gap"
    );
    let queued: i64 = sqlx::query_scalar("SELECT count(*) FROM retention_guild_purge_queue")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(
        queued, 1,
        "queued guild must stay queued while the schema gap exists"
    );
    sqlx::query("DROP TABLE retention_uncovered_fixture")
        .execute(pool)
        .await
        .unwrap();
    let (result, logs) = tick(pool, RetentionMode::Execute).await;
    result.unwrap();
    let settled = report_line(&logs);
    field(settled, "deletions_completed", 1);
    field(settled, "schema_gap_deferrals", 0);
    field(settled, "guild_purges_failed", 0);
    let complete: bool = sqlx::query_scalar("SELECT status = 'completed' AND receipt_id IS NOT NULL FROM retention_deletion_requests WHERE request_id = $1").bind(id).fetch_one(pool).await.unwrap();
    assert!(complete);
    let queued: i64 = sqlx::query_scalar("SELECT count(*) FROM retention_guild_purge_queue")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(queued, 0, "repaired run must purge the deferred guild");
    db.close().await.unwrap();
}

/// The exact time of a removal stays in the queue. A log may say how long the
/// purge has waited.
#[tokio::test]
async fn runtime_logs_name_a_queued_server_and_its_wait_but_not_when_it_was_queued() {
    let _serial = RUNTIME_LOCK.lock().await;
    let Some(db) = database().await else { return };
    let pool = db.pool();
    seed(pool).await;
    sqlx::raw_sql(
        "UPDATE retention_guild_purge_queue SET enqueued_at = '2026-02-03 04:05:06.789012+00';
         CREATE TABLE retention_uncovered_fixture (guild_id TEXT, member_id TEXT)",
    )
    .execute(pool)
    .await
    .unwrap();
    let (result, gapped) = tick(pool, RetentionMode::Execute).await;
    result.unwrap();
    let warning = gapped
        .lines()
        .find(|line| line.contains("retention guild purges deferred by schema coverage"))
        .unwrap();
    assert!(warning.starts_with("WARN ") && warning.contains("retention_uncovered_fixture"));
    let waited = warning
        .split_once(&format!("guilds=[(\"{DEPARTED}\", "))
        .and_then(|(_, rest)| rest.split_once(")]"))
        .and_then(|(waited, _)| waited.parse::<u64>().ok());
    assert!(
        waited.is_some_and(|secs| secs > 72 * 3600),
        "only the server and its wait in seconds: {warning}"
    );

    let (result, dry_run) = tick(pool, RetentionMode::DryRun).await;
    result.unwrap();
    sqlx::query("DROP TABLE retention_uncovered_fixture")
        .execute(pool)
        .await
        .unwrap();
    let (result, held) = tick_unconfirmed(pool, RetentionMode::Execute).await;
    result.unwrap();
    let (result, purged) = tick(pool, RetentionMode::Execute).await;
    result.unwrap();
    for logs in [gapped, dry_run, held, purged] {
        for time in ["4:05:06", "789012", "1770091506"] {
            assert!(!logs.contains(time), "the exact queue time: {logs}");
        }
    }
    db.close().await.unwrap();
}

fn heat_event_line<'a>(logs: &'a str, event: &str) -> &'a str {
    let plain = format!("message={event}");
    let quoted = format!("message=\"{event}\"");
    let events: Vec<_> = logs
        .lines()
        .filter(|line| {
            line.split_whitespace()
                .any(|part| part == plain || part == quoted)
        })
        .collect();
    assert_eq!(events.len(), 1, "expected one {event} event: {logs}");
    events[0]
}

#[tokio::test]
async fn voice_heat_expiry_counts_in_dry_run_and_deletes_in_execute() {
    let _serial = RUNTIME_LOCK.lock().await;
    let Some(db) = database().await else { return };
    let pool = db.pool();
    sqlx::query(
        "INSERT INTO voice_heat_hours (hour_start_utc, samples, occupancy_sum, last_observed_at)
         VALUES (now() - make_interval(days => 40), 12, 30, now() - make_interval(days => 40)),
                (now() - make_interval(days => 10), 12, 24, now() - make_interval(days => 10))",
    )
    .execute(pool)
    .await
    .unwrap();
    let (result, logs) = tick(pool, mode_from_setting(None).unwrap().unwrap()).await;
    result.unwrap();
    let preview = heat_event_line(&logs, "voice_heat_expiry");
    field(preview, "stale_rows", 1);
    field(preview, "horizon_days", 35);
    assert!(
        preview.contains("mode=DryRun") || preview.contains("mode=\"DryRun\""),
        "dry run must tag its preview: {preview}"
    );
    let _ = expiry_line(&logs);
    let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM voice_heat_hours")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(kept, 2, "dry run deletes nothing");
    let (result, logs) = tick(pool, RetentionMode::Execute).await;
    result.unwrap();
    let swept = heat_event_line(&logs, "voice_heat_expiry");
    field(swept, "stale_rows", 1);
    assert!(
        swept.contains("mode=Execute") || swept.contains("mode=\"Execute\""),
        "execute must tag its sweep: {swept}"
    );
    let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM voice_heat_hours")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(kept, 1, "fresh rows survive");
    let (result, logs) = tick(pool, RetentionMode::Execute).await;
    result.unwrap();
    field(heat_event_line(&logs, "voice_heat_expiry"), "stale_rows", 0);
    db.close().await.unwrap();
}

#[tokio::test]
async fn voice_heat_expiry_parks_without_table_access() {
    let _serial = RUNTIME_LOCK.lock().await;
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let role = format!("{}_heat", db.name());
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE ROLE {role};
         GRANT USAGE ON SCHEMA public TO {role};
         GRANT SELECT ON ALL TABLES IN SCHEMA public TO {role};
         REVOKE SELECT ON public.voice_heat_hours FROM {role};"
    )))
    .execute(pool)
    .await
    .unwrap();
    let restricted = sqlx::postgres::PgPoolOptions::new()
        .connect_with(
            pool.connect_options()
                .as_ref()
                .clone()
                .options([("role", role.as_str())]),
        )
        .await
        .unwrap();
    let (result, logs) = tick(&restricted, RetentionMode::DryRun).await;
    restricted.close().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP OWNED BY {role}; DROP ROLE {role}"
    )))
    .execute(pool)
    .await
    .unwrap();
    db.close().await.unwrap();
    result.unwrap();
    let parked = heat_event_line(&logs, "voice_heat_expiry_parked");
    field_str(parked, "reason", "no_table_access");
    assert!(!parked.contains("stale_rows="));
    assert!(report_line(&logs).contains("retention run completed"));
}

#[tokio::test]
async fn voice_heat_expiry_failure_keeps_report_and_retries() {
    let _serial = RUNTIME_LOCK.lock().await;
    let Some(db) = database().await else { return };
    let pool = db.pool();
    sqlx::query(
        "INSERT INTO voice_heat_hours (hour_start_utc, samples, occupancy_sum, last_observed_at)
         VALUES (now() - make_interval(days => 40), 12, 30, now() - make_interval(days => 40))",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::raw_sql("CREATE FUNCTION voice_heat_runtime_refuse() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'synthetic voice-heat refusal'; END $$; CREATE TRIGGER voice_heat_runtime_refuse BEFORE DELETE ON voice_heat_hours FOR EACH ROW EXECUTE FUNCTION voice_heat_runtime_refuse();").execute(pool).await.unwrap();
    let (result, logs) = tick(pool, RetentionMode::Execute).await;
    assert!(
        matches!(result, Err(ErrorClass::Database)),
        "a blocked voice-heat delete fails the tick as database, retryable"
    );
    let report = report_line(&logs);
    assert!(report.starts_with("WARN "));
    field_str(report, "game_aggregate_expiry_failed", "false");
    field_str(report, "voice_heat_expiry_failed", "true");
    assert_no_completed_line(&logs);
    assert_classified_db_error(heat_event_line(&logs, "voice_heat_expiry_failed"));
    assert!(!logs.contains("synthetic voice-heat refusal"));
    let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM voice_heat_hours")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(
        kept, 1,
        "failed delete keeps the stale row for a later retry"
    );
    sqlx::raw_sql("DROP TRIGGER voice_heat_runtime_refuse ON voice_heat_hours; DROP FUNCTION voice_heat_runtime_refuse();").execute(pool).await.unwrap();
    let (result, logs) = tick(pool, RetentionMode::Execute).await;
    result.unwrap();
    field(heat_event_line(&logs, "voice_heat_expiry"), "stale_rows", 1);
    let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM voice_heat_hours")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(kept, 0, "repaired run must expire the deferred row");
    db.close().await.unwrap();
}

#[tokio::test]
async fn game_aggregate_expiry_failure_still_expires_voice_heat_and_returns_err() {
    let _serial = RUNTIME_LOCK.lock().await;
    let Some(db) = database().await else { return };
    let pool = db.pool();
    const DENIED_GUILD: &str = "555555555555555556";
    sqlx::query("INSERT INTO game_activity_guild_aggregates (guild_id, game, total_play_ms, in_voice_ms, session_count) VALUES ($1, 'Apex', 600000, 0, 2)")
        .bind(DENIED_GUILD).execute(pool).await.unwrap();
    sqlx::query("UPDATE game_activity_guild_aggregates SET updated_at = now() - make_interval(days => 100) WHERE guild_id = $1")
        .bind(DENIED_GUILD).execute(pool).await.unwrap();
    sqlx::query(
        "INSERT INTO voice_heat_hours (hour_start_utc, samples, occupancy_sum, last_observed_at)
         VALUES (now() - make_interval(days => 40), 12, 30, now() - make_interval(days => 40))",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::raw_sql("CREATE FUNCTION aggregate_expiry_refuse() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'synthetic aggregate expiry refusal'; END $$; CREATE TRIGGER aggregate_expiry_refuse BEFORE DELETE ON game_activity_guild_aggregates FOR EACH ROW EXECUTE FUNCTION aggregate_expiry_refuse();").execute(pool).await.unwrap();
    let (result, logs) = tick(pool, RetentionMode::Execute).await;
    assert_eq!(
        result,
        Err(ErrorClass::Database),
        "the isolated aggregate failure is still returned: {logs}"
    );
    assert_classified_db_error(expiry_failure_line(&logs));
    assert_no_completed_line(&logs);
    assert!(
        report_line(&logs).contains("aggregate expiry failed"),
        "committed report names the failed aggregate sweep: {logs}"
    );
    field(heat_event_line(&logs, "voice_heat_expiry"), "stale_rows", 1);
    let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM voice_heat_hours")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(
        kept, 0,
        "healthy heat expiry runs despite the aggregate error"
    );
    let kept: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM game_activity_guild_aggregates WHERE guild_id = $1",
    )
    .bind(DENIED_GUILD)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(kept, 1, "the denied aggregate row remains for retry");
    sqlx::query(
        "INSERT INTO voice_heat_hours (hour_start_utc, samples, occupancy_sum, last_observed_at)
         VALUES (now() - make_interval(days => 40), 12, 30, now() - make_interval(days => 40))",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::raw_sql("CREATE FUNCTION heat_expiry_refuse() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'synthetic heat expiry refusal'; END $$; CREATE TRIGGER heat_expiry_refuse BEFORE DELETE ON voice_heat_hours FOR EACH ROW EXECUTE FUNCTION heat_expiry_refuse();").execute(pool).await.unwrap();
    let (result, logs) = tick(pool, RetentionMode::Execute).await;
    assert_eq!(result, Err(ErrorClass::Database));
    assert_no_completed_line(&logs);
    assert_classified_db_error(expiry_failure_line(&logs));
    assert_classified_db_error(heat_event_line(&logs, "voice_heat_expiry_failed"));
    let report = report_line(&logs);
    assert!(report.contains("aggregate expiry and voice-heat expiry failed"));
    field_str(report, "game_aggregate_expiry_failed", "true");
    field_str(report, "voice_heat_expiry_failed", "true");
    let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM voice_heat_hours")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(kept, 1, "failed heat expiry remains retryable");
    sqlx::raw_sql(
        "DROP TRIGGER heat_expiry_refuse ON voice_heat_hours; DROP FUNCTION heat_expiry_refuse();",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::raw_sql("DROP TRIGGER aggregate_expiry_refuse ON game_activity_guild_aggregates; DROP FUNCTION aggregate_expiry_refuse();").execute(pool).await.unwrap();
    db.close().await.unwrap();
}

/// The count of unqueued servers has all its locks and does not get on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stuck_count_of_unqueued_servers_holds_up_no_run_and_is_unknown() {
    let Some(db) = database().await else { return };
    let _serial = RUNTIME_LOCK.lock().await;
    let pool = db.pool();
    seed_expired_attendance(pool).await;
    sqlx::raw_sql(
        "ALTER TABLE scheduled_events RENAME TO scheduled_events_kept;
         CREATE VIEW scheduled_events AS SELECT '1' AS guild_id, '1' AS event_id FROM pg_sleep(60);",
    )
    .execute(pool)
    .await
    .unwrap();
    let metrics = two_bot_core::metrics::global();
    metrics.set_retention_unqueued_servers(Some(0));
    let membership = Arc::new(Membership::outside_every_server());
    let own_pool = db.independent_pool().await.unwrap();
    let count = crate::retention_unqueued::job(own_pool, Arc::clone(&membership));
    let count = tokio::spawn((count.action)());
    let stuck = "SELECT EXISTS (SELECT FROM pg_stat_activity
                     WHERE datname = current_database() AND wait_event = 'PgSleep')";
    while !sqlx::query_scalar::<_, bool>(stuck)
        .fetch_one(pool)
        .await
        .unwrap()
    {
        assert!(!count.is_finished(), "the count did not get stuck");
    }

    let run = crate::retention_jobs::job_with_cutover(
        pool.clone(),
        RetentionMode::Execute,
        V12Cutover::default(),
        membership,
    );
    (run.action)().await.unwrap();
    assert!(!count.is_finished(), "the run waited for the count");
    let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM event_voice_sessions")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(kept, 0);
    assert_eq!(count.await.unwrap(), Err(ErrorClass::Database));
    assert!(!metrics
        .render(None)
        .contains("two_bot_retention_unqueued_servers"));
    db.close().await.unwrap();
}

/// Both jobs keep the phase of their first run.
#[tokio::test]
async fn the_count_of_unqueued_servers_starts_between_two_retention_runs() {
    let pool = PgPool::connect_lazy("postgres://localhost/unused").unwrap();
    let run = crate::retention_jobs::job_with_cutover(
        pool.clone(),
        RetentionMode::Execute,
        V12Cutover::default(),
        Arc::default(),
    );
    let count = crate::retention_unqueued::job(pool, Arc::default());
    assert_eq!(count.cadence, run.cadence);
    let after = count.startup_jitter.saturating_sub(run.startup_jitter);
    assert!(after > run.timeout, "{after:?}");
    assert!(after + count.timeout < run.cadence, "{after:?}");
}
