#![cfg(test)]

use std::collections::HashMap;

use serde_json::{json, Value};
use two_bot_testsupport::TestDatabase;

use super::*;

use crate::discord_test_common::{MockRest, ScriptedResponse};

#[path = "community_scorecard_retry_db_tests.rs"]
mod retry_db;

fn executor(mock: &MockRest) -> ActionExecutor {
    crate::gateway::ensure_crypto_provider();
    ActionExecutor::with_proxy("synthetic-job-test-token".to_owned(), Some(mock.origin())).unwrap()
}

/// TOG-15758 decision: the community jobs sit outside the live-identity
/// capability fence because none of them writes to Discord. The presence probe
/// only reads the guild and roster, the scorecard and the inactivity sweep touch
/// Postgres alone. This pin fails the moment one of them (or the shared reads
/// they call) gains a Discord write verb: bind that job to a `LiveCapability`
/// in `activation::BootActivation` before it ships, as the ticker and the feed
/// poller are.
const WRITE_VERBS: [&str; 17] = [
    ".post_",
    ".delete_",
    ".put_",
    ".edit_",
    ".execute_",
    ".set_",
    ".ban(",
    ".unban(",
    ".kick",
    ".timeout_",
    ".purge",
    ".finish_interaction",
    ".sync_guild_commands",
    ".send_request",
    ".call_once_raw",
    ".recover_message",
    ".member_role_ids",
];

#[test]
fn community_jobs_have_no_discord_write_path() {
    let source = include_str!("community_jobs.rs");
    for verb in WRITE_VERBS {
        assert!(
            !source.contains(verb),
            "community_jobs.rs calls `{verb}`: a community job with a Discord write path must be \
             bound to a LiveCapability before it ships"
        );
    }
}

fn member(id: u64, bot: bool) -> Value {
    json!({"user": {"id": id.to_string(), "bot": bot}, "roles": []})
}

fn enabled_gates() -> ScorecardGates {
    ScorecardGates {
        enabled: true,
        recommendations_enabled: false,
        correction_cycles: 0,
    }
}

fn fresh_state(gates: ScorecardGates, inactivity_days: u64) -> State {
    State {
        capture_started_at: "2026-09-01T00:00:00.000Z".to_owned(),
        classifier_version: "community-v1".to_owned(),
        gates,
        inactivity_days,
        inactivity_sweep: Mutex::new(None),
        scorecard_lane: Mutex::new(()),
        probe_lease: Mutex::new(None),
    }
}

use two_bot_core::settings::{live_channel, LiveSettingsWriter, SettingRow, SettingsSnapshot};

/// Pure in-memory live snapshot: each publish bumps the revision so the poll
/// marks move and the rows land, exactly like a dashboard write + poll. No
/// database, no network, no process-environment reads.
struct LiveFixture {
    writer: LiveSettingsWriter,
    live: two_bot_core::settings::LiveSettings,
    revision: i64,
}

impl LiveFixture {
    fn new() -> Self {
        let (writer, live) = live_channel();
        Self {
            writer,
            live,
            revision: 0,
        }
    }

    fn publish(&mut self, rows: Vec<SettingRow>) {
        self.revision += 1;
        let revision = self.revision;
        self.writer.publish(&SettingsSnapshot { revision, rows });
    }
}

fn live_row(guild: &str, key: &str, value: Value) -> SettingRow {
    SettingRow {
        guild_id: guild.to_owned(),
        key: key.to_owned(),
        value,
        version: 1,
    }
}

const LIVE_GUILD: &str = "live-guild";
const OTHER_GUILD: &str = "other-live-guild";

fn boot_gates() -> ScorecardGates {
    ScorecardGates {
        enabled: true,
        recommendations_enabled: false,
        correction_cycles: 0,
    }
}

#[test]
fn scorecard_enable_applies_live_per_tick() {
    // Stored `0` disables over a boot `1`.
    let mut live = LiveFixture::new();
    live.publish(vec![live_row(
        LIVE_GUILD,
        "TWO_COMMUNITY_SCORECARD",
        json!(false),
    )]);
    let gates = live_scorecard_gates_with(&boot_gates(), LIVE_GUILD, Some(&live.live));
    assert!(!gates.enabled);
    // Stored `1` enables over a boot `0` (the resolve direction; the tick
    // only consults it when the job registered at boot).
    let boot_off = ScorecardGates {
        enabled: false,
        recommendations_enabled: false,
        correction_cycles: 0,
    };
    let mut live = LiveFixture::new();
    live.publish(vec![live_row(
        LIVE_GUILD,
        "TWO_COMMUNITY_SCORECARD",
        json!(true),
    )]);
    let gates = live_scorecard_gates_with(&boot_off, LIVE_GUILD, Some(&live.live));
    assert!(gates.enabled);
    // Delete hands the key back to boot; another guild's row never leaks.
    live.publish(vec![]);
    let gates = live_scorecard_gates_with(&boot_off, LIVE_GUILD, Some(&live.live));
    assert!(!gates.enabled);
    let mut live = LiveFixture::new();
    live.publish(vec![live_row(
        OTHER_GUILD,
        "TWO_COMMUNITY_SCORECARD",
        json!(false),
    )]);
    let gates = live_scorecard_gates_with(&boot_gates(), LIVE_GUILD, Some(&live.live));
    assert!(gates.enabled);
    // Parked poller layers nothing.
    let gates = live_scorecard_gates_with(&boot_gates(), LIVE_GUILD, None);
    assert_eq!(gates, boot_gates());
    // Foreign live rows never reach the scorecard vars.
    let mut live = LiveFixture::new();
    live.publish(vec![live_row(
        LIVE_GUILD,
        "TWO_RAID_JOIN_THRESHOLD",
        json!(1),
    )]);
    let gates = live_scorecard_gates_with(&boot_gates(), LIVE_GUILD, Some(&live.live));
    assert_eq!(gates, boot_gates());
}

use scorecard_retry::{decide, AttemptState, Decision, RETRY_DELAY_MS};

fn at(iso: &str) -> i64 {
    parse_iso_millis(iso).unwrap()
}

fn reserve(state: &mut AttemptState, now: i64) -> bool {
    match decide(state, now) {
        Decision::Attempt(next) => {
            *state = next;
            true
        }
        Decision::Wait | Decision::Skip => false,
    }
}

// Legacy retry cases use a fake clock and synthetic coverage/scoring failures,
// without timers, credentials, a database or a network.
fn transient_then_success(fail_coverage: bool) {
    let monday = at("2026-09-07T06:15:00.000Z");
    let mut state = AttemptState::default();
    let mut coverage_calls = 0;
    let mut scoring_calls = 0;
    let mut published = 0;
    for (now, succeeds) in [
        (monday, false),
        (monday + RETRY_DELAY_MS - 1, true),
        (monday + RETRY_DELAY_MS, true),
        (at("2026-09-07T06:59:00.000Z"), true),
        (at("2026-09-07T06:59:00.000Z"), true),
    ] {
        if !reserve(&mut state, now) {
            continue;
        }
        coverage_calls += 1;
        if !succeeds && fail_coverage {
            continue;
        }
        scoring_calls += 1;
        if succeeds {
            published += 1;
            state.completed = true;
        }
    }
    assert_eq!(coverage_calls, 2);
    assert_eq!(scoring_calls, if fail_coverage { 1 } else { 2 });
    assert_eq!(published, 1);
    assert_eq!(state.attempts, 2);
    assert_eq!(state.week_key, "2026-09-07");
    assert_eq!(
        previous_closed_week(monday),
        (
            "2026-08-31T00:00:00.000Z".to_owned(),
            "2026-09-07T00:00:00.000Z".to_owned(),
        )
    );
}

#[test]
fn scorecard_retries_transient_coverage_then_suppresses_duplicates() {
    transient_then_success(true);
}

#[test]
fn scorecard_retries_transient_scoring_then_suppresses_duplicates() {
    transient_then_success(false);
}

#[test]
fn scorecard_three_spaced_failures_and_new_monday_budget() {
    let monday = at("2026-09-07T06:15:00.000Z");
    let mut state = AttemptState::default();
    for minute in 15..=59 {
        for _ in 0..2 {
            reserve(&mut state, monday + (minute - 15) * 60_000);
            assert_eq!(
                state.attempts,
                if minute < 20 {
                    1
                } else if minute < 25 {
                    2
                } else {
                    3
                }
            );
        }
    }
    assert_eq!(decide(&state, monday + 600_000), Decision::Skip);
    assert!(reserve(&mut state, monday + 7 * 86_400_000));
    assert_eq!(state.attempts, 1);
    assert_eq!(state.week_key, "2026-09-14");
}

#[test]
fn scorecard_retry_never_catches_up_outside_monday_window() {
    let mut state = AttemptState::default();
    assert_eq!(
        decide(&state, at("2026-09-07T06:14:59.999Z")),
        Decision::Skip
    );
    assert!(reserve(&mut state, at("2026-09-07T06:59:59.999Z")));
    for now in [
        "2026-09-07T07:00:00.000Z",
        "2026-09-07T07:04:00.000Z",
        "2026-09-08T06:20:00.000Z",
        "2026-09-14T06:14:00.000Z",
    ] {
        assert_eq!(decide(&state, at(now)), Decision::Skip);
        assert_eq!(state.attempts, 1);
    }
    assert!(reserve(&mut state, at("2026-09-14T06:15:00.000Z")));
    assert_eq!(state.attempts, 1);
}

#[tokio::test]
async fn scorecard_eligible_ticks_do_not_overlap_even_across_weeks() {
    let state = fresh_state(enabled_gates(), 14);
    let _in_flight = state.scorecard_lane.lock().await;
    // A lazy pool deliberately has no listener. The busy lane must return
    // before any database access, just as the supervisor skips busy deadlines.
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://agent_test@agent-testdb:5432/agent_test")
        .unwrap();
    for now in [
        "2026-09-07T06:15:00.000Z",
        "2026-09-07T06:20:00.000Z",
        "2026-09-14T06:15:00.000Z",
    ] {
        scorecard_once(&pool, "guild-a", &state, at(now))
            .await
            .unwrap();
    }
    pool.close().await;
}

#[tokio::test(start_paused = true)]
async fn scorecard_stop_cancels_future_retry_ticks() {
    use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
    use tokio::sync::watch;

    let monday = at("2026-09-07T06:15:00.000Z");
    let clock = Arc::new(AtomicI64::new(monday));
    let attempts = Arc::new(AtomicUsize::new(0));
    let saved = Arc::new(Mutex::new(AttemptState::default()));
    let action = {
        let clock = clock.clone();
        let attempts = attempts.clone();
        let saved = saved.clone();
        Arc::new(move || {
            let clock = clock.clone();
            let attempts = attempts.clone();
            let saved = saved.clone();
            Box::pin(async move {
                if reserve(&mut *saved.lock().await, clock.load(Ordering::SeqCst)) {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    return Err(ErrorClass::Database);
                }
                Ok(())
            }) as jobs::JobFuture
        })
    };
    let (stop, shutdown) = watch::channel(false);
    let task = tokio::spawn(jobs::supervise(
        vec![Job {
            name: "community_scorecard",
            cadence: cadence(Kind::Scorecard),
            cadence_source: None,
            startup_jitter: Duration::ZERO,
            timeout: Duration::from_secs(120),
            action,
        }],
        jobs::statuses(&["community_scorecard"], false),
        shutdown,
    ));
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    stop.send(true).unwrap();
    task.await.unwrap().unwrap();
    clock.store(monday + RETRY_DELAY_MS, Ordering::SeqCst);
    tokio::time::advance(Duration::from_secs(300)).await;
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn truncated_presence_scan_persists_and_waits_24_hours_across_restart() {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert!(
            std::env::var("GITHUB_ACTIONS").is_err(),
            "CI must supply the guarded test database"
        );
        eprintln!("SKIP community job integration: TWO_TEST_DATABASE_URL is not set");
        return;
    };
    let fixture = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("create migrated agent-testdb fixture");
    let pool = fixture.pool();
    let guild = "3333";
    let counts = || ScriptedResponse::json(200, json!({"approximate_presence_count": 42}));
    let mut responses = vec![counts()];
    for page in 0..11 {
        let members: Vec<_> = (page * 1000 + 1..=page * 1000 + 1000)
            .map(|id| member(id, id % 10 == 0))
            .collect();
        responses.push(ScriptedResponse::json(200, json!(members)));
    }
    responses.extend([
        counts(), // Hourly tick, no scan.
        counts(), // One millisecond before 24 h, no scan.
        counts(), // Exactly 24 h: a new complete scan.
        ScriptedResponse::json(200, json!([member(1, true)])),
    ]);
    let mock = MockRest::start(responses, ScriptedResponse::status(500)).await;
    let rest = executor(&mock);
    let state = fresh_state(enabled_gates(), 14);
    let now = parse_iso_millis("2026-10-01T00:00:00.000Z").unwrap();
    presence_tick(pool, &rest, guild, &state, now)
        .await
        .unwrap();
    assert_eq!(
        mock.requests().len(),
        12,
        "one counts read + eleven roster requests"
    );
    // Recreate the executor and job state. The persisted marker gates the scan.
    let restarted = executor(&mock);
    let restarted_state = fresh_state(enabled_gates(), 14);
    presence_tick(pool, &restarted, guild, &restarted_state, now + 3_600_000)
        .await
        .unwrap();
    presence_tick(
        pool,
        &restarted,
        guild,
        &restarted_state,
        now + BOT_FLOOR_MAX_AGE_MS as i64 - 1,
    )
    .await
    .unwrap();
    assert_eq!(mock.requests().len(), 14, "no premature roster rescan");
    presence_tick(
        pool,
        &restarted,
        guild,
        &restarted_state,
        now + BOT_FLOOR_MAX_AGE_MS as i64,
    )
    .await
    .unwrap();
    assert_eq!(mock.requests().len(), 16, "24 h boundary rescans");
    let rows: Vec<(i32, Option<i32>, bool)> = sqlx::query_as(
        "SELECT approximate_presence_count, bot_floor, bot_floor_scan_truncated
           FROM presence_probe WHERE guild_id=$1 ORDER BY observed_at",
    )
    .bind(guild)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        [
            (42, None, true),
            (42, None, false),
            (42, None, false),
            (42, Some(1), false)
        ]
    );
    mock.shutdown().await;
    fixture.close().await.unwrap();
}

/// Overlap guard (TOG-12142): a concurrent trigger skips before any REST
/// call, the in-flight cycle still records its row, and the lease clears so
/// the next tick runs normally.
#[tokio::test]
async fn overlapping_probe_trigger_skips_and_inflight_cycle_records() {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert!(
            std::env::var("GITHUB_ACTIONS").is_err(),
            "CI must supply the guarded test database"
        );
        eprintln!("SKIP community job integration: TWO_TEST_DATABASE_URL is not set");
        return;
    };
    let fixture = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("create migrated agent-testdb fixture");
    let pool = fixture.pool().clone();
    let guild = "3333";
    let counts = || ScriptedResponse::json(200, json!({"approximate_presence_count": 42}));
    let members = vec![member(5000, false), member(5001, true), member(5002, true)];
    // The roster page is gated: the first cycle parks inside the scan holding
    // the lease while the concurrent trigger fires. The default keeps serving
    // counts so the post-skip tick proves the normal cycle is unaffected.
    let (mock, gate) = MockRest::start_gated(
        vec![counts(), ScriptedResponse::json(200, json!(members))],
        counts(),
    )
    .await;
    let rest = executor(&mock);
    let state = Arc::new(fresh_state(enabled_gates(), 14));
    let t0 = parse_iso_millis("2026-09-28T01:00:00.000Z").unwrap();

    let first = {
        let pool = pool.clone();
        let rest = rest.clone();
        let state = Arc::clone(&state);
        tokio::spawn(async move { presence_tick(&pool, &rest, guild, &state, t0).await })
    };
    tokio::time::timeout(Duration::from_secs(5), gate.wait_for_request())
        .await
        .expect("the first cycle must reach the gated roster scan");
    assert!(
        !first.is_finished(),
        "the roster scan is still withheld: the lease is held"
    );
    // Concurrent trigger while the first cycle holds the lease: skips before
    // any REST call and writes no row.
    presence_tick(&pool, &rest, guild, &state, t0)
        .await
        .unwrap();
    assert_eq!(
        mock.requests().len(),
        2,
        "counts plus the gated roster page; the skipped trigger calls nothing"
    );
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM presence_probe WHERE guild_id=$1")
        .bind(guild)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 0, "a skipped trigger writes nothing");
    gate.release();
    tokio::time::timeout(Duration::from_secs(5), first)
        .await
        .expect("the first cycle finishes after release")
        .unwrap()
        .unwrap();
    assert!(
        state.probe_lease.lock().await.is_none(),
        "the lease clears when the cycle finishes"
    );
    // Normal cycle unaffected: an hour later the tick runs and records.
    presence_tick(&pool, &rest, guild, &state, t0 + 3_600_000)
        .await
        .unwrap();
    let rows: Vec<(i32, Option<i32>)> = sqlx::query_as(
        "SELECT approximate_presence_count, bot_floor FROM presence_probe
          WHERE guild_id=$1 ORDER BY observed_at",
    )
    .bind(guild)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows, vec![(42, Some(2)), (42, None)]);
    mock.shutdown().await;
    fixture.close().await.unwrap();
}

/// Overlap guard (TOG-12142): a lease older than `PRESENCE_PROBE_LEASE_MS`
/// is presumed dead and taken over on the spot, while a fresh holder still
/// makes the next trigger skip.
#[tokio::test]
async fn stale_probe_lease_is_taken_over() {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert!(
            std::env::var("GITHUB_ACTIONS").is_err(),
            "CI must supply the guarded test database"
        );
        eprintln!("SKIP community job integration: TWO_TEST_DATABASE_URL is not set");
        return;
    };
    let fixture = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("create migrated agent-testdb fixture");
    let pool = fixture.pool().clone();
    let guild = "3333";
    let mock = MockRest::start(
        vec![
            ScriptedResponse::json(200, json!({"approximate_presence_count": 42})),
            ScriptedResponse::json(200, json!([member(5000, false)])),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let rest = executor(&mock);
    let state = fresh_state(enabled_gates(), 14);
    let t0 = parse_iso_millis("2026-09-28T01:00:00.000Z").unwrap();
    // A holder from before the lease window is dead: this trigger runs.
    *state.probe_lease.lock().await = Some(t0 - PRESENCE_PROBE_LEASE_MS as i64 - 1);
    presence_tick(&pool, &rest, guild, &state, t0)
        .await
        .unwrap();
    let rows: Vec<(i32, Option<i32>)> = sqlx::query_as(
        "SELECT approximate_presence_count, bot_floor FROM presence_probe
          WHERE guild_id=$1 ORDER BY observed_at",
    )
    .bind(guild)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows, vec![(42, Some(0))]);
    assert!(
        state.probe_lease.lock().await.is_none(),
        "the lease clears after the takeover cycle"
    );
    // A fresh holder blocks the next trigger: skip, no REST, no row.
    *state.probe_lease.lock().await = Some(t0);
    presence_tick(&pool, &rest, guild, &state, t0)
        .await
        .unwrap();
    assert_eq!(
        mock.requests().len(),
        2,
        "a concurrent trigger calls nothing"
    );
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM presence_probe WHERE guild_id=$1")
        .bind(guild)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 1, "a skipped trigger writes nothing");
    mock.shutdown().await;
    fixture.close().await.unwrap();
}

/// One gateway join persists exactly one `member_joined` fact: the
/// invite-attributed source and inviter survive the round trip, and a
/// redelivered burst loses the idempotency race (`record_fact` returns
/// `false`), so retried joins never inflate counts.
#[tokio::test]
#[ignore = "needs a disposable test database; routed to a check.yml step"]
async fn member_join_fact_round_trip_dedupes() {
    use two_bot_core::community_store::{member_join_fact, member_join_metadata, record_fact};
    use two_bot_core::{classify, ClassifyInput};

    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert!(
            std::env::var("GITHUB_ACTIONS").is_err(),
            "CI must supply the guarded test database"
        );
        eprintln!("SKIP community job integration: TWO_TEST_DATABASE_URL is not set");
        return;
    };
    let fixture = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("create migrated agent-testdb fixture");
    let pool = fixture.pool().clone();
    let guild = "3333";
    let actor = ClassifyInput {
        guild_id: guild.to_owned(),
        actor_id: "7001".to_owned(),
        is_bot: false,
        webhook_id: None,
        is_staff_automation: false,
        is_raid: false,
        is_staging: false,
        is_test: false,
    };
    let config = ClassifierConfig::from_map(&HashMap::new());
    let verdict = classify(&config, &actor);
    assert_eq!(verdict.classification, "eligible_human");
    // The gateway event id is `guild:member:joined_at`, mirroring the
    // `MemberAdd` path in `two-bot-discord`'s pipeline.
    let occurred_at = "2026-09-20T12:00:00.000Z";
    let write = member_join_fact(
        guild,
        &actor,
        occurred_at,
        "3333:7001:2026-09-20T12:00:00.000Z",
        "invite:abc",
        verdict,
        member_join_metadata(Some(9001)),
    );
    assert_eq!(
        write.idempotency_key,
        "member-join:3333:7001:2026-09-20T12:00:00.000Z",
    );
    assert!(
        record_fact(&pool, &write)
            .await
            .expect("first join inserts"),
        "first join wins the idempotency race"
    );
    assert!(
        !record_fact(&pool, &write).await.expect("retry dedupes"),
        "a redelivered burst returns false, never a second row"
    );
    let rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM community_facts WHERE guild_id=$1 AND event_type='member_joined'",
    )
    .bind(guild)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(rows, 1, "exactly one fact row for the join");
    let (source, metadata): (String, Option<String>) =
        sqlx::query_as("SELECT source, metadata FROM community_facts WHERE idempotency_key=$1")
            .bind(&write.idempotency_key)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(source, "invite:abc");
    assert_eq!(
        metadata.as_deref(),
        Some("{\"inviterId\":\"9001\"}"),
        "the inviter attribution survives the round trip"
    );

    fixture
        .close()
        .await
        .expect("drop disposable test database");
}
