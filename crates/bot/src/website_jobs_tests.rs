use super::*;

#[path = "live_settings_context_fixture.rs"]
mod live_settings_context_fixture;

use serde_json::json;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};
use two_bot_core::{apply_web_contract, RankKey};
use two_bot_testsupport::{guard_database_url, TestDatabase};

use crate::{
    activation::fixtures,
    discord_test_common::{MockRest, ScriptedResponse},
};

use crate::tracing_capture;

#[path = "website_event_age_acceptance_tests.rs"]
mod website_event_age_acceptance_tests;

const HOME_RANK_FIXTURE: &str = "prospect=11,member=12";

/// Key, member count, holders count and snapshot time from `web_v1.rank_counts`.
type RankCountRow = (String, Option<i32>, Option<i32>, Option<String>);

#[test]
fn rank_deadlines_follow_every_tenth_counter_deadline() {
    for sample in [0, 1_296, u64::MAX] {
        let [(counter_kind, counter, counter_offset), (rank_kind, rank, rank_offset), (events_kind, events, events_offset)] =
            website_tick_schedules(sample);
        assert!(matches!(counter_kind, Kind::Counter));
        assert!(matches!(rank_kind, Kind::Rank));
        assert!(matches!(events_kind, Kind::Events));
        assert_eq!(counter, Duration::from_millis(LIVE_COUNTER_INTERVAL_MS));
        assert_eq!(rank, Duration::from_millis(RANK_SNAPSHOT_INTERVAL_MS));
        assert_eq!(events, Duration::from_millis(SCHEDULED_EVENTS_INTERVAL_MS));
        assert_eq!(events_offset, counter_offset + counter / 2);
        assert!(rank_offset <= Duration::from_secs(5));
        for tick in 0..144 {
            let counter_deadline = counter_offset + counter * (tick * 10);
            let rank_deadline = rank_offset + rank * tick;
            assert_eq!(rank_deadline - counter_deadline, Duration::from_secs(1));
        }
    }
}

fn renamed_home_rank_roles() -> Value {
    json!({"id": LIVE_GUILD_ID, "roles": [
        {"id": "11", "name": "Newcomer", "managed": false},
        {"id": "12", "name": "Regular", "managed": false},
        {"id": "13", "name": "Member", "managed": false},
    ]})
}

#[test]
fn home_rank_ids_require_current_unmanaged_roles_without_name_fallback() {
    let config = RankLadderConfig::for_guild(LIVE_GUILD_ID, Some(HOME_RANK_FIXTURE));
    let roles = renamed_home_rank_roles();
    let ladder = config.resolve(LIVE_GUILD_ID, &roles).unwrap();
    assert_eq!(ladder.len(), 2);
    assert_eq!(ladder[1].key, RankKey::Member);
    assert_eq!(ladder[1].role_id, "12");

    let mut missing = roles.clone();
    missing["roles"].as_array_mut().unwrap().remove(1);
    let capture = tracing_capture::Capture::default();
    tracing::subscriber::with_default(capture.clone(), || {
        assert_eq!(
            config.resolve(LIVE_GUILD_ID, &missing),
            Err(ErrorClass::Configuration)
        );
    });
    let log = capture.text();
    assert!(log.contains("Member missing"));
    assert!(!log.contains("Newcomer"));
    assert!(!log.contains(LIVE_GUILD_ID));
    let mut duplicate = roles.clone();
    duplicate["roles"]
        .as_array_mut()
        .unwrap()
        .push(roles["roles"][1].clone());
    assert_eq!(
        config.resolve(LIVE_GUILD_ID, &duplicate),
        Err(ErrorClass::Configuration)
    );
    let mut managed = roles.clone();
    managed["roles"][1]["managed"] = json!(true);
    assert_eq!(
        config.resolve(LIVE_GUILD_ID, &managed),
        Err(ErrorClass::Configuration)
    );
    let mut wrong_guild = roles;
    wrong_guild["id"] = json!("2222");
    assert_eq!(
        config.resolve(LIVE_GUILD_ID, &wrong_guild),
        Err(ErrorClass::Rest)
    );
    let outside = RankLadderConfig::for_guild("2222", Some(HOME_RANK_FIXTURE));
    assert!(matches!(outside, RankLadderConfig::ByName));
    assert_eq!(
        outside.resolve("2222", &wrong_guild),
        Err(ErrorClass::Configuration)
    );
}

#[test]
fn home_rank_config_refuses_invalid_or_incomplete_bindings() {
    for config in [
        "".to_owned(),
        "prospect=11".to_owned(),
        "member=12,prospect=11".to_owned(),
        format!("{HOME_RANK_FIXTURE},soldier=13,veteran=14,legend=15"),
        HOME_RANK_FIXTURE.replace("member=12", "member=11"),
        HOME_RANK_FIXTURE.replace("member=12", "member=012"),
        HOME_RANK_FIXTURE.replace("member=12", &format!("member={}", u128::from(u64::MAX) + 1)),
        HOME_RANK_FIXTURE.replace("member=12", &format!("member={LIVE_GUILD_ID}")),
        HOME_RANK_FIXTURE.replace("member=12", "prospect=12"),
        format!("{HOME_RANK_FIXTURE},"),
    ] {
        let config = RankLadderConfig::for_guild(LIVE_GUILD_ID, Some(&config));
        assert_eq!(
            config.resolve(LIVE_GUILD_ID, &renamed_home_rank_roles()),
            Err(ErrorClass::Configuration)
        );
    }
}

#[tokio::test]
async fn home_rank_tick_publishes_member_without_prospect_and_fails_closed_on_a_missing_role() {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert!(
            std::env::var("GITHUB_ACTIONS").is_err(),
            "CI must supply the guarded test database"
        );
        return;
    };
    let fixture = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("create migrated agent-testdb fixture");
    let pool = fixture.pool();
    apply_web_contract(pool).await.unwrap();
    for (index, anomaly) in two_bot_core::RAID_ANOMALIES.iter().enumerate() {
        let (start, _) = two_bot_core::window_bounds(anomaly.start, anomaly.end).unwrap();
        sqlx::query("INSERT INTO members (guild_id, member_id, joined_at, is_bot) VALUES ($1,$2,$3::timestamptz,FALSE)")
            .bind(LIVE_GUILD_ID).bind((9100 + index).to_string()).bind(start).execute(pool).await.unwrap();
    }
    // What the five-rank ladder left behind.
    for sql in [
        "UPDATE rank_ladder SET role_id = '15' WHERE rank_key = 'legend'",
        "INSERT INTO rank_snapshots (guild_id, rank_key, member_count, holders_count, snapshot_at)
         VALUES ('326474832151838730', 'legend', 7, 7, '2026-12-01T00:00:00.000Z')",
    ] {
        sqlx::query(sql).execute(pool).await.unwrap();
    }
    let retired = || {
        sqlx::query_as::<_, (String, Option<String>, i32, String)>(
            "SELECT r.rank_label, r.role_id, s.member_count, s.snapshot_at
               FROM rank_ladder r JOIN rank_snapshots s USING (rank_key)
              WHERE rank_key = 'legend'",
        )
        .fetch_one(pool)
    };
    let retired_before = retired().await.unwrap();

    let mut missing_member_role = renamed_home_rank_roles();
    missing_member_role["roles"]
        .as_array_mut()
        .unwrap()
        .remove(1);
    let mut first_page: Vec<_> = (1..998).map(|id| member(id, true, &[])).collect();
    first_page.push(member(998, false, &["11"]));
    first_page.push(member(999, false, &["11", "12"]));
    first_page.push(member(1000, false, &["12"]));
    let mock = MockRest::start(
        vec![
            ScriptedResponse::json(200, json!(first_page)),
            ScriptedResponse::json(200, json!([member(1001, false, &["15"])])),
            ScriptedResponse::json(200, renamed_home_rank_roles()),
            ScriptedResponse::json(200, json!([member(1000, false, &["11"])])),
            ScriptedResponse::json(200, missing_member_role),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let rest = executor(&mock);
    let observation = ObservationLane::default();
    let (_shutdown, receiver) = watch::channel(false);
    let config = RankLadderConfig::for_guild(LIVE_GUILD_ID, Some(HOME_RANK_FIXTURE));

    let (counter, rank) = tokio::join!(
        biased;
        run_once(Kind::Counter, pool, &rest, LIVE_GUILD_ID, &observation, &receiver),
        snapshot_once(Kind::Rank, pool, &rest, LIVE_GUILD_ID, &observation, &receiver, config),
    );
    counter.unwrap();
    rank.unwrap();
    let requests = mock.requests();
    assert_eq!(requests.len(), 3, "one two-page scan and one guild read");
    assert_eq!(
        discord_route(&requests[2].path),
        format!("/guilds/{LIVE_GUILD_ID}")
    );
    let published = || async {
        let counts: Vec<RankCountRow> = sqlx::query_as(
            "SELECT rank_key, member_count, holders_count, snapshot_at
               FROM web_v1.rank_counts ORDER BY rank_order",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        let members: Vec<(String, Option<String>)> =
            sqlx::query_as("SELECT member_id, rank_key FROM member_ranks ORDER BY member_id")
                .fetch_all(pool)
                .await
                .unwrap();
        (counts, members)
    };
    let before = published().await;
    let counts: Vec<_> = before
        .0
        .iter()
        .map(|(key, count, holders, _)| (key.as_str(), *count, *holders))
        .collect();
    assert_eq!(
        counts,
        [("prospect", Some(1), Some(2)), ("member", Some(2), Some(2))]
    );
    let ranks: Vec<_> = before
        .1
        .iter()
        .map(|(id, rank)| (id.as_str(), rank.as_deref()))
        .collect();
    assert_eq!(
        ranks,
        [
            ("1000", Some("member")),
            ("1001", None),
            ("998", Some("prospect")),
            ("999", Some("member")),
        ],
        "a Member without Prospect publishes; a retired role gives no rank"
    );
    let ladder: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT rank_key, role_id FROM web_v1.rank_ladder ORDER BY role_id")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(
        ladder,
        [
            ("prospect".to_owned(), Some("11".to_owned())),
            ("member".to_owned(), Some("12".to_owned())),
        ]
    );
    assert_eq!(
        retired().await.unwrap(),
        retired_before,
        "old rows are kept"
    );

    observation.watch.mark_dirty();
    assert_eq!(
        snapshot_once(
            Kind::Rank,
            pool,
            &rest,
            LIVE_GUILD_ID,
            &observation,
            &receiver,
            config
        )
        .await,
        Err(ErrorClass::Configuration)
    );
    assert_eq!(
        published().await,
        before,
        "a missing role publishes nothing"
    );
    let requests = mock.requests();
    assert_eq!(requests.len(), 5);
    let member_route = format!("/guilds/{LIVE_GUILD_ID}/members");
    for (index, after) in [(0, "after=0"), (1, "after=1000"), (3, "after=0")] {
        let path = &requests[index].path;
        assert_eq!(discord_route(path), member_route);
        let (_, query) = path.split_once('?').unwrap();
        let mut params: Vec<_> = query.split('&').collect();
        params.sort_unstable();
        assert_eq!(params, [after, "limit=1000"]);
    }
    assert!(requests.iter().all(|request| request.method == "GET"));
    mock.shutdown().await;
    fixture
        .close()
        .await
        .expect("drop disposable test database");
}

#[test]
fn raw_event_carries_confirmed_end_null_and_rejects_malformed_types() {
    let event = |end: Option<Value>| {
        let mut value = json!({
            "id": "3201",
            "guild_id": "2222",
            "name": "Night",
            "scheduled_start_time": "2026-09-06T18:00:00Z",
            "status": 1,
        });
        if let Some(end) = end {
            value["scheduled_end_time"] = end;
        }
        raw_event(&value, "2222")
    };
    let confirmed = event(Some(json!("2026-09-06T20:00:00Z"))).unwrap();
    assert_eq!(
        confirmed.scheduled_end_time.as_deref(),
        Some("2026-09-06T20:00:00Z")
    );
    assert_eq!(event(Some(Value::Null)).unwrap().scheduled_end_time, None);
    assert_eq!(event(None).unwrap().scheduled_end_time, None);
    assert!(event(Some(json!(5))).is_err());
    let malformed = event(Some(json!("not-a-date"))).unwrap();
    assert!(two_bot_core::scheduled_events::normalize_event(&malformed).is_none());
}

#[test]
fn admission_lazy_pool_rejects_query_secrets_before_sqlx_logging() {
    let capture = tracing_capture::Capture::default();
    tracing::subscriber::with_default(capture.clone(), || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let error = admission_pool("postgres://fixture:fixture-password@127.0.0.1:1/fixture?api_key=fixture-admission-query-secret").unwrap_err();
            assert_eq!(error, "invalid admission authority");
            let error = admission_pool("postgres://fixture-user:fixture-db-password@ep-fixture-host.us-east-2.aws.neon.tech/fixture-db?sslmode=disable").unwrap_err();
            assert_eq!(error, "invalid admission authority");
            assert!(!error.contains("fixture"));
            tracing::warn!("website admission capture remains active");
        });
    });
    let text = capture.text();
    assert!(text.contains("website admission capture remains active"));
    assert!(!text.contains("fixture-admission-query-secret"));
    assert!(!text.contains("fixture-db-password"));
    assert!(!text.contains("ep-fixture-host"));
    assert!(!text.contains("ignoring unrecognized connect parameter"));
}

/// Threat-model F6: the shared admission fence refuses plaintext, unverified
/// and wrong-host URLs with fixed strings before SQLx parses or connects, and
/// the `LocalOnly` happy path builds a lazy pool with no socket. Mirrors
/// `crates/store/tests/tls_refusal.rs`.
#[test]
fn admission_pool_tls_fence_refuses_plaintext_and_wrong_hosts() {
    use two_bot_core::database_tls::TlsPolicy;
    let cases = [
        (
            "postgres://fixture-user:fixture-db-password@ep-fixture-host.us-east-2.aws.neon.tech/fixture-db?sslmode=disable",
            TlsPolicy::Required,
            "database sslmode does not require TLS",
        ),
        (
            "postgres://fixture-user:fixture-db-password@ep-fixture-host.us-east-2.aws.neon.tech/fixture-db?sslmode=prefer",
            TlsPolicy::Required,
            "database sslmode does not require TLS",
        ),
        (
            "postgres://fixture-user:fixture-db-password@ep-fixture-host.us-east-2.aws.neon.tech/fixture-db",
            TlsPolicy::Required,
            "database URL must set sslmode under the required TLS policy",
        ),
        (
            "postgres://fixture-user:fixture-db-password@fixture-host/fixture-db?sslmode=verify-full",
            TlsPolicy::Required,
            "local database host is refused under the required TLS policy",
        ),
        (
            "postgres://fixture-user:fixture-db-password@ep-fixture-host.us-east-2.aws.neon.tech/fixture-db?sslmode=verify-full",
            TlsPolicy::LocalOnly,
            "remote database host is refused under the local-only TLS policy",
        ),
        (
            "postgres://fixture-user:fixture-db-password@fixture-host/fixture-db?sslmode=fixture-mode",
            TlsPolicy::LocalOnly,
            "unsupported database sslmode",
        ),
    ];
    let capture = tracing_capture::Capture::default();
    tracing::subscriber::with_default(capture.clone(), || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            for (url, policy, expected) in cases {
                let error = admission_pool_with_tls(url, policy).unwrap_err();
                assert_eq!(error, expected, "{url}");
                assert!(!error.contains("fixture"), "TLS refusal echoed the URL");
            }
            for (url, policy) in [
                (
                    "postgres://fixture:fixture-password@127.0.0.1:1/fixture?sslmode=disable",
                    TlsPolicy::LocalOnly,
                ),
                (
                    "postgres://fixture:fixture-password@127.0.0.1:1/fixture",
                    TlsPolicy::LocalOnly,
                ),
                (
                    "postgres://fixture-user:fixture-db-password@ep-fixture-host.us-east-2.aws.neon.tech/fixture-db?sslmode=verify-full",
                    TlsPolicy::Required,
                ),
            ] {
                let pool = admission_pool_with_tls(url, policy).unwrap();
                assert_eq!(pool.size(), 0);
                pool.close().await;
            }
            tracing::warn!("website admission capture remains active");
        });
    });
    let text = capture.text();
    assert!(text.contains("website admission capture remains active"));
    assert!(!text.contains("fixture"), "TLS refusal reached logs");
    assert!(!text.contains("ignoring unrecognized connect parameter"));
}

async fn tick(
    kind: Kind,
    pool: &PgPool,
    rest: &ActionExecutor,
    guild: &str,
    observation: &ObservationLane,
) -> Result<(), ErrorClass> {
    let (_stop, shutdown) = watch::channel(false);
    run_once(kind, pool, rest, guild, observation, &shutdown).await
}

fn executor(mock: &MockRest) -> ActionExecutor {
    crate::gateway::ensure_crypto_provider();
    ActionExecutor::with_proxy("synthetic-job-test-token".to_owned(), Some(mock.origin())).unwrap()
}

fn member(id: u64, bot: bool, roles: &[&str]) -> Value {
    json!({"user": {"id": id.to_string(), "bot": bot}, "roles": roles})
}

fn event() -> Value {
    json!({"id":"3000", "guild_id":"2222", "name":"Test night", "scheduled_start_time":"2026-10-01T19:00:00Z", "status":1, "channel_id":null, "description":"fixture"})
}

/// TOG-15758: a job the identity fence refuses is absent from the supervised
/// set, so `/readyz` lists it parked and never running, while the staging pair
/// with the same environment unparks both posting jobs.
#[tokio::test]
async fn refused_identity_parks_the_posting_jobs_in_the_readyz_status_map() {
    let gates = two_bot_core::FeatureGates::from_map(&std::collections::HashMap::from([
        ("TWO_AUTOMATIONS".to_owned(), "1".to_owned()),
        ("TWO_ANNOUNCEMENTS".to_owned(), "1".to_owned()),
    ]))
    .unwrap();
    let action: jobs::JobAction = Arc::new(|| Box::pin(async { Ok(()) }));
    let register = |activation: &BootActivation| {
        let mut registered = Vec::new();
        registered.extend(scheduled_jobs::register_fenced(
            gates,
            activation,
            action.clone(),
        ));
        registered.extend(feed_jobs::register_fenced(
            gates,
            activation,
            action.clone(),
            String::new(),
        ));
        registered
    };
    let posting = [scheduled_jobs::NAMES[0], feed_jobs::NAME];

    let registered = register(&fixtures::staging());
    let status = registered_statuses(&registered, &[]).await.unwrap();
    let entries = status.read().await;
    for name in posting {
        assert!(
            !entries[name].parked,
            "{name} registers on the staging pair"
        );
    }
    drop(entries);

    let registered = register(&fixtures::live());
    assert!(registered.is_empty(), "live identity builds no posting job");
    let status = registered_statuses(&registered, &[]).await.unwrap();
    let entries = status.read().await;
    for name in posting {
        assert!(entries[name].parked, "{name} is parked on the live pair");
        assert!(!entries[name].running);
    }
}

#[tokio::test]
async fn bot_floor_scan_caps_requests_and_never_returns_a_partial_count() {
    use two_bot_core::BotFloorScan;

    for total in [0_u64, 23, 999, 1000, 10_000, 10_999, 11_000, 11_001, 12_000] {
        let mut responses = Vec::new();
        for start in (0..=total).step_by(1000) {
            let page: Vec<_> = (start + 1..=(start + 1000).min(total))
                .map(|id| member(id, id % 10 == 0, &[]))
                .collect();
            responses.push(ScriptedResponse::json(200, json!(page)));
        }
        let mock = MockRest::start(responses, ScriptedResponse::status(500)).await;
        let outcome = bot_floor_scan(&executor(&mock), "2222").await.unwrap();
        let expected = if total >= 11_000 {
            BotFloorScan::Truncated
        } else {
            BotFloorScan::Complete((total / 10) as i64)
        };
        assert_eq!(outcome, expected, "guild size {total}");
        let requests = mock.requests();
        assert_eq!(requests.len(), ((total / 1000 + 1) as usize).min(11));
        for (index, request) in requests.iter().enumerate() {
            let (_, query) = request.path.split_once('?').unwrap();
            let params: std::collections::HashMap<_, _> = query
                .split('&')
                .map(|pair| pair.split_once('=').unwrap())
                .collect();
            assert_eq!(params["limit"], "1000");
            assert_eq!(params["after"], (index * 1000).to_string());
        }
        mock.shutdown().await;
    }
}

#[tokio::test]
async fn bot_floor_scan_errors_do_not_retry_or_report_a_count() {
    for response in [
        ScriptedResponse::status(403),
        ScriptedResponse::status(429),
        ScriptedResponse::status(500),
        ScriptedResponse::json(200, json!({"not":"array"})),
        ScriptedResponse::json(200, json!([member(2, false, &[]), member(2, true, &[])])),
    ] {
        let mock = MockRest::start(vec![response], ScriptedResponse::status(500)).await;
        assert_eq!(
            bot_floor_scan(&executor(&mock), "2222").await,
            Err(ErrorClass::Rest)
        );
        assert_eq!(mock.requests().len(), 1, "wire request is not retried");
        mock.shutdown().await;
    }
}

/// Discord path without the API prefix or query string.
fn discord_route(path: &str) -> &str {
    let path = path.strip_prefix("/api/v10").unwrap_or(path);
    match path.split_once('?') {
        Some((route, _)) => route,
        None => path,
    }
}

#[tokio::test]
async fn rank_diagnostic_capture_reproduces_collision_and_detects_same_case_leaks() {
    use tracing::Instrument as _;

    let capture = tracing_capture::global();
    let case = "rank-diagnostic-control";
    let sibling = "rank-diagnostic-control-sibling";
    let probe_id = u64::MAX.to_string();
    let probe_name = "rank-capture-private-role-<script>sentinel</script>";
    let mine = async {
        tracing::debug!(target: "sqlx::query", elapsed = "7.79999ms", "synthetic query timing");
        tokio::task::yield_now().await;
        tracing::warn!("Legend missing matches=0");
    }
    .instrument(tracing::info_span!("rank_diagnostic", capture_case = case));
    let poison = async {
        tracing::warn!(role_id = %probe_id, role_name = probe_name, "Legend missing matches=0; sibling role sentinel capture_case={case}");
        tokio::task::yield_now().await;
    }
    .instrument(tracing::info_span!(
        "rank_diagnostic",
        capture_case = sibling
    ));
    tokio::join!(mine, poison);
    tracing::warn!(role_name = probe_name, "unattributed role sentinel");

    let logs = capture.text_for_case(Some(case));
    assert!(
        logs.contains("79999"),
        "the old numeric probe collides with timing alone"
    );
    assert!(logs.contains("Legend missing matches=0"));
    for private in [probe_id.as_str(), probe_name] {
        assert!(
            !logs.contains(private),
            "sibling diagnostics must not contaminate this tick"
        );
        assert!(capture.text_for_case(Some(sibling)).contains(private));
    }
    assert!(capture
        .text_for_case(Some("rank-diagnostic-absent"))
        .is_empty());

    async {
        tokio::task::yield_now().await;
        tracing::debug!(target: "synthetic_dependency", role_id = %probe_id, role_name = probe_name, "same-case role sentinel");
    }
    .instrument(tracing::info_span!("rank_diagnostic", capture_case = case))
    .await;
    let logs = capture.text_for_case(Some(case));
    for private in [probe_id.as_str(), probe_name] {
        assert!(
            logs.contains(private),
            "same-case leaks must remain detectable"
        );
    }

    let multiline = "rank-diagnostic-multiline";
    async {
        tokio::task::yield_now().await;
        tracing::debug!(target: "synthetic_dependency", "{} {}\ncontinued dependency diagnostic", probe_id, probe_name);
    }
    .instrument(tracing::info_span!("rank_diagnostic", capture_case = multiline))
    .await;
    let logs = capture.text_for_case(Some(multiline));
    assert!(logs.contains("\ncontinued dependency diagnostic"));
    for private in [probe_id.as_str(), probe_name] {
        assert!(
            logs.contains(private),
            "multiline leaks must remain detectable"
        );
    }
}

/// A ladder missing the Member rung refuses with `Configuration`, writes
/// nothing, sends no Discord write, and names the failing rung by its fixed
/// label. Attribute the global capture to the exercised tick, including its
/// dependency diagnostics, without including fixture setup or sibling tests.
#[tokio::test]
async fn rank_tick_missing_rung_names_the_rung_and_writes_nothing() {
    use tracing::Instrument as _;

    let capture = tracing_capture::global();
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert!(
            std::env::var("GITHUB_ACTIONS").is_err(),
            "CI must supply the guarded test database"
        );
        eprintln!("SKIP rank ladder diagnostic: TWO_TEST_DATABASE_URL is not set");
        return;
    };
    let fixture = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("create migrated agent-testdb fixture");
    let pool = fixture.pool().clone();
    apply_web_contract(&pool).await.unwrap();
    let guild = "2222";
    for (index, anomaly) in two_bot_core::RAID_ANOMALIES.iter().enumerate() {
        let (start, _) = two_bot_core::window_bounds(anomaly.start, anomaly.end).unwrap();
        sqlx::query("INSERT INTO members (guild_id, member_id, joined_at, is_bot) VALUES ($1,$2,$3::timestamptz,FALSE)")
            .bind(guild).bind((9100 + index).to_string()).bind(start).execute(&pool).await.unwrap();
    }
    let probe_id = u64::MAX.to_string();
    let probe_name = "ladder-probe-evil-<script>alert(1)</script>";
    let members = json!([member(1000, false, &["11"])]);
    let roles = json!({"roles": [
        {"id": "11", "name": "Prospect"},
        {"id": probe_id, "name": probe_name},
    ]});
    let mock = MockRest::start(
        vec![
            ScriptedResponse::json(200, members),
            ScriptedResponse::json(200, roles),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let observation = ObservationLane::default();
    let case = "rank-tick-missing-rung";
    let outcome = tick(Kind::Rank, &pool, &executor(&mock), guild, &observation)
        .instrument(tracing::info_span!("rank_diagnostic", capture_case = case))
        .await;
    let logs = capture.text_for_case(Some(case));
    assert_eq!(outcome, Err(ErrorClass::Configuration));
    for query in [
        "SELECT count(*) FROM rank_snapshots WHERE guild_id=$1",
        "SELECT count(*) FROM member_ranks WHERE guild_id=$1",
        "SELECT count(*) FROM member_exclusions WHERE guild_id=$1",
    ] {
        let rows: i64 = sqlx::query_scalar(query)
            .bind(guild)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 0, "{query} wrote on a refused ladder");
    }
    let requests = mock.requests();
    assert_eq!(requests.len(), 2, "roster plus guild reads only");
    for request in &requests {
        assert_eq!(request.method, "GET", "refused tick sends no Discord write");
    }
    mock.shutdown().await;
    fixture
        .close()
        .await
        .expect("drop disposable test database");
    assert!(
        logs.contains("Member missing matches=0"),
        "missing exact rung diagnostic in logs"
    );
    for leaked in [probe_id.as_str(), probe_name] {
        let record = logs.lines().find(|line| line.contains(leaked));
        assert!(
            !logs.contains(leaked),
            "logs leaked synthetic {leaked:?}: {record:?}"
        );
    }
}

/// A lazy pool that never connects: reaching storage surfaces `Database`, so
/// a `Rest` outcome proves the refusal happened before any write. Mirrors the
/// snapshot suite's poison pool (sibling test modules cannot share it).
fn unconnected_pool() -> PgPool {
    guard_database_url("postgres://agent_test:@agent-testdb:5432/two_bot_test_poison")
        .expect("seam pool must reject ambient PostgreSQL connection settings");
    PgPoolOptions::new()
        .acquire_timeout(Duration::from_millis(20))
        .connect_lazy_with(
            PgConnectOptions::new_without_pgpass()
                .host("agent-testdb")
                .port(5432)
                .username("agent_test")
                .password("")
                .database("two_bot_test_poison"),
        )
}

#[tokio::test]
async fn events_seam_refuses_malformed_before_storage() {
    let mock = MockRest::start(
        vec![ScriptedResponse::json(200, json!([event(), json!(null)]))],
        ScriptedResponse::status(403),
    )
    .await;
    let pool = unconnected_pool();
    let (_stop, shutdown) = watch::channel(false);
    let outcome = snapshot_events_once(
        &pool,
        &executor(&mock),
        "2222",
        &shutdown,
        "2026-10-01T18:00:00.000Z",
    )
    .await;
    assert_eq!(mock.requests().len(), 1);
    assert_eq!(
        outcome,
        Err(ErrorClass::Rest),
        "one malformed row through the seam must refuse before storage"
    );
    mock.shutdown().await;
    pool.close().await;
}

/// One Events tick against raw wire bytes (not a re-serialized `Value`) and a
/// poison pool. Returns the tick outcome plus the mock-side request count.
async fn run_events_tick_raw(wire: Vec<u8>) -> (Result<(), ErrorClass>, usize) {
    let mock = MockRest::start(
        vec![ScriptedResponse {
            body: wire,
            ..ScriptedResponse::status(200)
        }],
        ScriptedResponse::status(403),
    )
    .await;
    let pool = unconnected_pool();
    let (_stop, shutdown) = watch::channel(false);
    let outcome = run_once(
        Kind::Events,
        &pool,
        &executor(&mock),
        "2222",
        &ObservationLane::default(),
        &shutdown,
    )
    .await;
    let requests = mock.requests().len();
    mock.shutdown().await;
    pool.close().await;
    (outcome, requests)
}

/// One valid event wrapped in JSON-insignificant whitespace so the wire body is
/// exactly `target_len` bytes while its re-serialization stays tiny. A cap
/// measured over the re-serialized value would admit every leg below.
fn whitespace_padded_wire(target_len: usize) -> Vec<u8> {
    let compact = event().to_string();
    let mut wire = Vec::with_capacity(target_len);
    wire.push(b'[');
    wire.extend(std::iter::repeat_n(
        b' ',
        target_len - compact.len() - 2, // '[' + event + ']'
    ));
    wire.extend_from_slice(compact.as_bytes());
    wire.push(b']');
    assert_eq!(wire.len(), target_len);
    let reserialized: Value = serde_json::from_slice(&wire).unwrap();
    assert!(
        reserialized.to_string().len() < 1024,
        "the re-serialization must stay far under the cap, or this leg \
         cannot distinguish a wire measure from a re-serialized one"
    );
    wire
}

#[tokio::test]
async fn events_tick_refuses_whitespace_padded_wire_body_over_cap() {
    let (outcome, requests) =
        run_events_tick_raw(whitespace_padded_wire(MAX_SCHEDULED_EVENTS_BODY_BYTES + 1)).await;
    assert_eq!(requests, 1, "the tick must fetch before it can refuse");
    assert_eq!(
        outcome,
        Err(ErrorClass::Rest),
        "a wire body 1 byte over cap must refuse even when its re-serialization \
         is tiny; reaching the poison pool would surface a database error instead"
    );
}

/// The seam's injected stamp — not store time — is what the mirror stores and
/// orders by. A fresh row must carry the injected stamp exactly, and a seeded
/// newer row must survive a snapshot taken with a still-fresh older injected
/// stamp. The epoch-claim gate, not the age guard, rolls the older snapshot
/// back, so the newer row survives with its stamp untouched.
/// Stamping at store time instead of using the injected value
/// fails both assertions: the fresh row would carry now(), and the older
/// snapshot would win the epoch claim and clobber the seeded row.
#[tokio::test]
async fn events_seam_stores_the_injected_stamp_and_keeps_newer_rows() {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert!(
            std::env::var("GITHUB_ACTIONS").is_err(),
            "CI must supply the guarded test database"
        );
        eprintln!("SKIP seam stamp integration: TWO_TEST_DATABASE_URL is not set");
        return;
    };
    let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("create migrated agent-testdb fixture");
    let pool = db.pool();
    apply_web_contract(pool).await.unwrap();
    let now = OffsetDateTime::now_utc();
    let observed_at = (now - time::Duration::seconds(30))
        .format(&Rfc3339)
        .unwrap();
    let newer_at = (now - time::Duration::seconds(10))
        .format(&Rfc3339)
        .unwrap();
    let mut seeded = event();
    seeded["guild_id"] = json!("3333");
    let seed = normalize_events(&[raw_event(&seeded, "3333").unwrap()]).unwrap();
    replace_events(pool, "3333", &newer_at, &seed)
        .await
        .unwrap();
    let mut fresh = event();
    fresh["id"] = json!("3001");
    let mock = MockRest::start(
        vec![
            ScriptedResponse::json(200, json!([fresh])),
            ScriptedResponse::json(200, json!([seeded])),
        ],
        ScriptedResponse::status(403),
    )
    .await;
    let (_stop, shutdown) = watch::channel(false);
    snapshot_events_once(pool, &executor(&mock), "2222", &shutdown, &observed_at)
        .await
        .unwrap();
    snapshot_events_once(pool, &executor(&mock), "3333", &shutdown, &observed_at)
        .await
        .unwrap();
    assert_eq!(mock.requests().len(), 2);
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT guild_id, event_id, updated_at FROM scheduled_events \
         WHERE guild_id IN ('2222', '3333') ORDER BY guild_id, event_id",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        [
            ("2222".to_owned(), "3001".to_owned(), observed_at),
            ("3333".to_owned(), "3000".to_owned(), newer_at),
        ],
        "the fresh row must carry the injected stamp exactly (not store time), \
         and the seeded newer row must survive the older snapshot"
    );
    mock.shutdown().await;
    db.close().await.unwrap();
}

#[tokio::test]
async fn events_seam_refuses_malformed_observed_at_before_storage() {
    for observed_at in ["", "not-a-timestamp", "2026-99-99T25:61:61Z"] {
        let mock = MockRest::start(
            vec![ScriptedResponse::json(200, json!([event()]))],
            ScriptedResponse::status(500),
        )
        .await;
        let pool = unconnected_pool();
        pool.close().await;
        let (_stop, shutdown) = watch::channel(false);
        let outcome =
            snapshot_events_once(&pool, &executor(&mock), "2222", &shutdown, observed_at).await;
        let requests = mock.requests();
        mock.shutdown().await;
        assert_eq!(
            outcome,
            Err(ErrorClass::Configuration),
            "invalid observation time must refuse before publication; Database would mean storage was reached"
        );
        assert!(requests.len() <= 1, "invalid timestamps must not retry");
        assert!(requests.iter().all(|request| request.method == "GET"));
        assert_eq!(pool.size(), 0, "the closed pool must stay offline");
    }
}

/// Seed independently of the mirror writer, with an epoch older than the
/// 301-second observation. Without the age guard, the incoming snapshot would
/// win the epoch claim and overwrite or delete the last-good rows.
async fn assert_stale_events_preserve_last_good(body: Value) {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert!(
            std::env::var("GITHUB_ACTIONS").is_err(),
            "CI must supply the guarded test database"
        );
        eprintln!("SKIP stale event retention: TWO_TEST_DATABASE_URL is not set");
        return;
    };
    let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("create migrated agent-testdb fixture");
    let pool = db.pool();
    apply_web_contract(pool).await.unwrap();
    let seed_at = (OffsetDateTime::now_utc() - time::Duration::seconds(600))
        .format(&Rfc3339)
        .unwrap();
    sqlx::query(
        "INSERT INTO scheduled_events \
         (guild_id, event_id, name, starts_at, channel_id, description, status, updated_at) \
         VALUES ('2222', '3000', 'Café 🎉', '2026-10-25T19:00:00.000Z', '4444', \
                 E'Line one\\nLine two — unchanged', 'scheduled', $1), \
                ('2222', '3001', 'Second event', '2026-10-26T20:30:00.000Z', NULL, \
                 NULL, 'active', $1)",
    )
    .bind(&seed_at)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO scheduled_events_claim (guild_id, epoch) VALUES ('2222', $1)")
        .bind(&seed_at)
        .execute(pool)
        .await
        .unwrap();
    let read_rows = "SELECT to_jsonb(e) FROM scheduled_events e ORDER BY guild_id, event_id";
    let before: Vec<Value> = sqlx::query_scalar(read_rows).fetch_all(pool).await.unwrap();
    let expected = vec![
        json!({
            "guild_id": "2222", "event_id": "3000", "name": "Café 🎉",
            "starts_at": "2026-10-25T19:00:00.000Z", "channel_id": "4444",
            "description": "Line one\nLine two — unchanged", "status": "scheduled",
            "updated_at": seed_at
        }),
        json!({
            "guild_id": "2222", "event_id": "3001", "name": "Second event",
            "starts_at": "2026-10-26T20:30:00.000Z", "channel_id": null,
            "description": null, "status": "active", "updated_at": seed_at
        }),
    ];
    let mock = MockRest::start(
        vec![ScriptedResponse::json(200, body)],
        ScriptedResponse::status(500),
    )
    .await;
    let (_stop, shutdown) = watch::channel(false);
    let observed_at = (OffsetDateTime::now_utc() - time::Duration::seconds(301))
        .format(&Rfc3339)
        .unwrap();
    let outcome =
        snapshot_events_once(pool, &executor(&mock), "2222", &shutdown, &observed_at).await;
    let after: Vec<Value> = sqlx::query_scalar(read_rows).fetch_all(pool).await.unwrap();
    let epochs: Vec<(String, String)> =
        sqlx::query_as("SELECT guild_id, epoch FROM scheduled_events_claim ORDER BY guild_id")
            .fetch_all(pool)
            .await
            .unwrap();
    let requests = mock.requests();
    mock.shutdown().await;
    db.close().await.expect("drop disposable test database");
    assert_eq!(
        before, expected,
        "independent seed pins every last-good field"
    );
    assert_eq!(
        outcome,
        Ok(()),
        "301-second snapshots must skip successfully"
    );
    assert_eq!(
        after, before,
        "the stale path must preserve every stored field, UTF-8 byte, null, timestamp and row"
    );
    assert_eq!(
        epochs,
        [("2222".to_owned(), seed_at)],
        "an age-refused snapshot must not advance the committed epoch"
    );
    assert!(requests.len() <= 1, "stale snapshots must not retry");
    assert!(requests.iter().all(|request| request.method == "GET"));
}

#[tokio::test]
async fn events_seam_age_301_changed_rows_preserve_all_last_good_fields() {
    assert_stale_events_preserve_last_good(json!([
        {
            "id": "3000", "guild_id": "2222", "name": "Stale replacement",
            "scheduled_start_time": "2026-11-01T21:00:00Z", "status": 2,
            "channel_id": "5555", "description": "Must not replace the stored bytes"
        },
        {
            "id": "3002", "guild_id": "2222", "name": "Must not be inserted",
            "scheduled_start_time": "2026-11-02T22:00:00Z", "status": 1,
            "channel_id": null, "description": null
        }
    ]))
    .await;
}
