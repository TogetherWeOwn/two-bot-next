use super::*;
use serde_json::json;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use two_bot_core::apply_web_contract;
use two_bot_testsupport::{guard_database_url, TestDatabase};

use crate::discord_test_common::{MockRest, ScriptedResponse};

fn executor(mock: &MockRest) -> ActionExecutor {
    crate::gateway::ensure_crypto_provider();
    ActionExecutor::with_proxy(
        "synthetic-snapshot-test-token".to_owned(),
        Some(mock.origin()),
    )
    .unwrap()
}

fn event(id: &str) -> Value {
    json!({"id":id, "guild_id":"2222", "name":"Test night", "scheduled_start_time":"2026-10-01T19:00:00Z", "status":1})
}

fn malformed_snapshots() -> Vec<Value> {
    let mut malformed = vec![
        json!(null),
        json!(true),
        json!(false),
        json!(0),
        json!(42),
        json!(""),
        json!("event"),
        json!([]),
        json!({}),
    ];
    for field in ["channel_id", "description"] {
        for value in [json!(42), json!(true), json!(false), json!([]), json!({})] {
            let mut row = event("3001");
            row[field] = value;
            malformed.push(row);
        }
    }
    for value in [
        json!(null),
        json!("1"),
        json!(true),
        json!(1.5),
        json!(0),
        json!([]),
        json!({}),
    ] {
        let mut row = event("3001");
        row["status"] = value;
        malformed.push(row);
    }
    malformed
        .into_iter()
        .flat_map(|bad| {
            [
                json!([bad.clone()]),
                json!([event("3000"), bad.clone()]),
                json!([bad, event("3000")]),
            ]
        })
        .collect()
}

/// A lazy pool never connects unless malformed/stopped work reaches storage.
/// Its short acquire timeout bounds a regression, and only the test service is named.
fn poison_pool() -> PgPool {
    guard_database_url("postgres://agent_test:@agent-testdb:5432/two_bot_test_poison")
        .expect("poison pool must reject ambient PostgreSQL connection settings");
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
async fn malformed_event_elements_and_optionals_never_reach_storage() {
    let snapshots = malformed_snapshots();
    let mock = MockRest::start(
        snapshots
            .iter()
            .cloned()
            .map(|v| ScriptedResponse::json(200, v))
            .collect(),
        ScriptedResponse::status(403),
    )
    .await;
    let pool = poison_pool();
    let (_stop, shutdown) = watch::channel(false);
    for snapshot in &snapshots {
        assert_eq!(
            run_once(
                Kind::Events,
                &pool,
                &executor(&mock),
                "2222",
                &ObservationLane::default(),
                &shutdown
            )
            .await,
            Err(ErrorClass::Rest),
            "{snapshot}"
        );
    }
    assert_eq!(mock.requests().len(), snapshots.len());
    mock.shutdown().await;
    pool.close().await;
}

#[test]
fn valid_optional_combinations_keep_their_representation() {
    let channel_values = [
        None,
        Some(Value::Null),
        Some(json!("4000")),
        Some(json!("4001")),
    ];
    let description_values = [
        None,
        Some(Value::Null),
        Some(json!("")),
        Some(json!("value")),
    ];
    for channel in &channel_values {
        for description in &description_values {
            let mut row = event("3000");
            if let Some(value) = channel {
                row["channel_id"] = value.clone();
            }
            if let Some(value) = description {
                row["description"] = value.clone();
            }
            let normalized = normalize_events(&[raw_event(&row, "2222").unwrap()]).unwrap();
            assert_eq!(
                normalized[0].channel_id.as_deref(),
                channel.as_ref().and_then(Value::as_str)
            );
            assert_eq!(
                normalized[0].description.as_deref(),
                description.as_ref().and_then(Value::as_str)
            );
            assert_eq!(normalized[0].starts_at, "2026-10-01T19:00:00.000Z");
        }
    }
}

#[test]
fn canonical_snowflake_extremes_are_accepted() {
    let max = u64::MAX.to_string();
    for (id, channel) in [("1", max.as_str()), (max.as_str(), "1")] {
        let mut row = event(id);
        row["channel_id"] = json!(channel);
        let normalized = normalize_events(&[raw_event(&row, "2222").unwrap()]).unwrap();
        assert_eq!(normalized.len(), 1);
        assert_eq!(normalized[0].channel_id.as_deref(), Some(channel));
    }
}

#[tokio::test]
async fn stopped_or_closed_attempts_and_queued_observations_do_no_io() {
    let pool = poison_pool();
    let mock = MockRest::start(vec![], ScriptedResponse::status(403)).await;
    let rest = executor(&mock);
    for kind in [Kind::Counter, Kind::Rank, Kind::Events] {
        for closed in [false, true] {
            let (stop, shutdown) = watch::channel(!closed);
            if closed {
                drop(stop);
            }
            assert_eq!(
                run_once(
                    kind,
                    &pool,
                    &rest,
                    "2222",
                    &ObservationLane::default(),
                    &shutdown
                )
                .await,
                Ok(())
            );
        }
    }
    for kind in [Kind::Counter, Kind::Rank] {
        let observation = ObservationLane::default();
        let held = observation.lock().await;
        let (stop, shutdown) = watch::channel(false);
        let attempt = run_once(kind, &pool, &rest, "2222", &observation, &shutdown);
        tokio::pin!(attempt);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut attempt)
                .await
                .is_err()
        );
        stop.send_replace(true);
        stop.send_replace(true);
        tokio::time::timeout(Duration::from_secs(1), &mut attempt)
            .await
            .unwrap()
            .unwrap();
        drop(held);
    }
    assert!(mock.requests().is_empty());
    mock.shutdown().await;
    pool.close().await;
}

async fn fixture() -> Option<TestDatabase> {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert!(
            std::env::var("GITHUB_ACTIONS").is_err(),
            "CI must supply the guarded test database"
        );
        eprintln!("SKIP snapshot DB integration: TWO_TEST_DATABASE_URL is not set");
        return None;
    };
    let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .unwrap();
    apply_web_contract(db.pool()).await.unwrap();
    Some(db)
}

async fn mirror(pool: &PgPool) -> Vec<String> {
    let mut rows = Vec::new();
    for table in [
        "scheduled_events",
        "web_contract_meta",
        "guild_counters",
        "counter_snapshots",
        "rank_snapshots",
        "rank_ladder",
        "member_ranks",
        "member_exclusions",
    ] {
        let sql = sqlx::AssertSqlSafe(format!(
            "SELECT to_jsonb(t)::text FROM {table} t ORDER BY to_jsonb(t)::text"
        ));
        rows.extend(
            sqlx::query_scalar::<_, String>(sql)
                .fetch_all(pool)
                .await
                .unwrap(),
        );
    }
    rows
}

#[tokio::test]
async fn rank_rescans_after_a_stale_handoff_or_a_failed_counter_tick() {
    let Some(db) = fixture().await else {
        return;
    };
    let guild = "2222";
    for (index, anomaly) in two_bot_core::RAID_ANOMALIES.iter().enumerate() {
        let (start, _) = two_bot_core::window_bounds(anomaly.start, anomaly.end).unwrap();
        sqlx::query("INSERT INTO members (guild_id, member_id, joined_at, is_bot) VALUES ($1,$2,$3::timestamptz,FALSE)")
            .bind(guild).bind((9100 + index).to_string()).bind(start).execute(db.pool()).await.unwrap();
    }

    let roster_watch = RosterWatch::leaked_live();
    for (handoff_guild, age, failed_counter, current_generation) in [
        (
            guild,
            ROSTER_RECONCILE_INTERVAL + Duration::from_millis(1),
            false,
            true,
        ),
        (guild, Duration::ZERO, true, false),
        (guild, Duration::ZERO, false, false),
        ("3333", Duration::ZERO, false, true),
    ] {
        let mock = MockRest::start(vec![], ScriptedResponse::status(403)).await;
        let rest = executor(&mock);
        let (_stop, shutdown) = watch::channel(false);
        let observation = ObservationLane::with_watch(
            Some(CounterRoster {
                guild: handoff_guild.to_owned(),
                started_at: Instant::now() - age,
                generation: roster_watch.generation() + u64::from(!current_generation),
                members: Observed::at_for_test(&now_iso(), Vec::new()),
            }),
            roster_watch,
        );
        if failed_counter {
            assert_eq!(
                run_once(
                    Kind::Counter,
                    db.pool(),
                    &rest,
                    guild,
                    &observation,
                    &shutdown
                )
                .await,
                Err(ErrorClass::Rest)
            );
        }
        assert_eq!(
            run_once(Kind::Rank, db.pool(), &rest, guild, &observation, &shutdown).await,
            Err(ErrorClass::Rest)
        );
        let requests = mock.requests();
        assert_eq!(requests.len(), if failed_counter { 2 } else { 1 });
        assert!(requests
            .iter()
            .all(|request| request.path.contains("/members?")));
        mock.shutdown().await;
    }
    db.close().await.expect("drop disposable test database");
}

/// Two bots overlap in a deploy. The old one reads the members first, but its
/// scan is slow, so it is ready to publish after the new one has published.
#[tokio::test]
async fn a_slow_rank_tick_never_replaces_a_newer_snapshot() {
    let Some(db) = fixture().await else {
        return;
    };
    let guild = "2222";
    for (index, anomaly) in two_bot_core::RAID_ANOMALIES.iter().enumerate() {
        let (start, _) = two_bot_core::window_bounds(anomaly.start, anomaly.end).unwrap();
        sqlx::query("INSERT INTO members (guild_id, member_id, joined_at, is_bot) VALUES ($1,$2,$3::timestamptz,FALSE)")
            .bind(guild).bind((9100 + index).to_string()).bind(start).execute(db.pool()).await.unwrap();
    }
    let roster = |roles: Value| {
        let page = json!([{"user": {"id": "1000", "bot": false}, "roles": roles}]);
        ScriptedResponse::json(200, page)
    };
    let roles = || {
        let roles = json!([{"id": "11", "name": "Prospect"}, {"id": "12", "name": "Member"}]);
        ScriptedResponse::json(200, json!({ "roles": roles }))
    };
    let (old, gate) = MockRest::start_gated_at(
        vec![roster(json!(["11"])), roles()],
        ScriptedResponse::status(500),
        0,
    )
    .await;
    let new = MockRest::start(
        vec![roster(json!(["11", "12"])), roles()],
        ScriptedResponse::status(500),
    )
    .await;
    let (old_rest, new_rest) = (executor(&old), executor(&new));
    let (old_lane, new_lane) = (ObservationLane::default(), ObservationLane::default());
    let (_stop, shutdown) = watch::channel(false);

    let slow = run_once(
        Kind::Rank,
        db.pool(),
        &old_rest,
        guild,
        &old_lane,
        &shutdown,
    );
    let overtake = async {
        gate.wait_for_request().await;
        // Stamps have millisecond precision.
        tokio::time::sleep(Duration::from_millis(5)).await;
        run_once(
            Kind::Rank,
            db.pool(),
            &new_rest,
            guild,
            &new_lane,
            &shutdown,
        )
        .await
        .unwrap();
        let published = mirror(db.pool()).await;
        gate.release();
        published
    };
    let (slow, published) = tokio::join!(slow, overtake);
    assert_eq!(slow, Ok(()));
    assert_eq!(mirror(db.pool()).await, published);
    let shown: Vec<(String, Option<i32>)> =
        sqlx::query_as("SELECT rank_key, member_count FROM web_v1.rank_counts")
            .fetch_all(db.pool())
            .await
            .unwrap();
    assert_eq!(
        shown,
        [
            ("prospect".to_owned(), Some(0)),
            ("member".to_owned(), Some(1))
        ]
    );
    assert_eq!(old.requests().len(), 2, "the old bot finished its reads");
    old.shutdown().await;
    new.shutdown().await;
    db.close().await.expect("drop disposable test database");
}

/// The same overlap for the member count. Somebody leaves after the old bot has
/// asked for the members.
#[tokio::test]
async fn a_slow_counter_tick_never_replaces_a_newer_count() {
    let Some(db) = fixture().await else {
        return;
    };
    let guild = "2222";
    for (index, anomaly) in two_bot_core::RAID_ANOMALIES.iter().enumerate() {
        let (start, _) = two_bot_core::window_bounds(anomaly.start, anomaly.end).unwrap();
        sqlx::query("INSERT INTO members (guild_id, member_id, joined_at, is_bot) VALUES ($1,$2,$3::timestamptz,FALSE)")
            .bind(guild).bind((9100 + index).to_string()).bind(start).execute(db.pool()).await.unwrap();
    }
    let roster = |people: u64| {
        let page: Vec<Value> = (1..=people)
            .map(|id| json!({"user": {"id": id.to_string(), "bot": false}, "roles": []}))
            .collect();
        ScriptedResponse::json(200, json!(page))
    };
    let (old, gate) =
        MockRest::start_gated_at(vec![roster(10)], ScriptedResponse::status(500), 0).await;
    let new = MockRest::start(vec![roster(9)], ScriptedResponse::status(500)).await;
    let (old_rest, new_rest) = (executor(&old), executor(&new));
    let (old_lane, new_lane) = (ObservationLane::default(), ObservationLane::default());
    let (_stop, shutdown) = watch::channel(false);
    let tick = |rest, lane| run_once(Kind::Counter, db.pool(), rest, guild, lane, &shutdown);
    let overtake = async {
        gate.wait_for_request().await;
        // Stamps have millisecond precision.
        tokio::time::sleep(Duration::from_millis(5)).await;
        tick(&new_rest, &new_lane).await.unwrap();
        gate.release();
    };
    let (slow, ()) = tokio::join!(tick(&old_rest, &old_lane), overtake);
    assert_eq!(slow, Ok(()));
    let shown: Option<i32> =
        sqlx::query_scalar("SELECT human_member_count FROM web_v1.live_counts")
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(shown, Some(9));
    old.shutdown().await;
    new.shutdown().await;
    db.close().await.expect("drop disposable test database");
}

#[tokio::test]
async fn malformed_responses_preserve_full_mirror_and_valid_replacement_is_atomic() {
    let Some(db) = fixture().await else {
        return;
    };
    let pool = db.pool();
    let (_stop, shutdown) = watch::channel(false);
    let observation = ObservationLane::default();
    let seed = normalize_events(&[raw_event(&event("3000"), "2222").unwrap()]).unwrap();
    replace_events(pool, "2222", "2026-09-30T12:00:00.123Z", &seed)
        .await
        .unwrap();
    replace_events(pool, "3333", "2026-09-30T12:00:00.123Z", &seed)
        .await
        .unwrap();
    let before = mirror(pool).await;
    let snapshots = malformed_snapshots();
    let mock = MockRest::start(
        snapshots
            .iter()
            .cloned()
            .map(|v| ScriptedResponse::json(200, v))
            .collect(),
        ScriptedResponse::status(403),
    )
    .await;
    let rest = executor(&mock);
    for snapshot in &snapshots {
        assert_eq!(
            run_once(Kind::Events, pool, &rest, "2222", &observation, &shutdown).await,
            Err(ErrorClass::Rest),
            "{snapshot}"
        );
        assert_eq!(
            mirror(pool).await,
            before,
            "invalid response changed rows/timestamps/contract pin: {snapshot}"
        );
    }
    mock.shutdown().await;

    sqlx::query(
        "ALTER TABLE scheduled_events ADD CONSTRAINT fixture_reject CHECK (event_id <> '3999')",
    )
    .execute(pool)
    .await
    .unwrap();
    let mut optionals = Vec::new();
    for (i, channel) in [
        None,
        Some(Value::Null),
        Some(json!("4000")),
        Some(json!("4001")),
    ]
    .into_iter()
    .enumerate()
    {
        for (j, description) in [
            None,
            Some(Value::Null),
            Some(json!("")),
            Some(json!("value")),
        ]
        .into_iter()
        .enumerate()
        {
            let mut row = event(&(3100 + i * 4 + j).to_string());
            if let Some(value) = &channel {
                row["channel_id"] = value.clone();
            }
            if let Some(value) = description {
                row["description"] = value;
            }
            optionals.push(row);
        }
    }
    let mock = MockRest::start(
        vec![
            ScriptedResponse::json(200, json!([event("3001"), event("3999")])),
            ScriptedResponse::json(200, json!(optionals)),
            ScriptedResponse::json(200, json!([])),
        ],
        ScriptedResponse::status(403),
    )
    .await;
    let rest = executor(&mock);
    assert_eq!(
        run_once(Kind::Events, pool, &rest, "2222", &observation, &shutdown).await,
        Err(ErrorClass::Database)
    );
    assert_eq!(
        mirror(pool).await,
        before,
        "failed replacement was not atomic"
    );
    run_once(Kind::Events, pool, &rest, "2222", &observation, &shutdown)
        .await
        .unwrap();
    type EventRow = (String, Option<String>, Option<String>, String, String);
    let rows: Vec<EventRow> = sqlx::query_as(
        "SELECT event_id, channel_id, description, starts_at, updated_at FROM scheduled_events WHERE guild_id='2222' ORDER BY event_id"
    ).fetch_all(pool).await.unwrap();
    assert_eq!(rows.len(), 16);
    for (actual, expected) in rows.iter().zip(&optionals) {
        assert_eq!(actual.0, expected["id"].as_str().unwrap());
        assert_eq!(actual.1.as_deref(), expected["channel_id"].as_str());
        assert_eq!(actual.2.as_deref(), expected["description"].as_str());
        assert_eq!(actual.3, "2026-10-01T19:00:00.000Z");
        assert_eq!(actual.4, rows[0].4, "one replacement has one timestamp");
    }
    let pin: String =
        sqlx::query_scalar("SELECT guild_id FROM web_contract_meta WHERE singleton=TRUE")
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(pin, "2222");
    run_once(Kind::Events, pool, &rest, "2222", &observation, &shutdown)
        .await
        .unwrap();
    let remaining: Vec<String> =
        sqlx::query_scalar("SELECT guild_id FROM scheduled_events ORDER BY guild_id")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(
        remaining,
        ["3333"],
        "valid empty response clears only its own guild"
    );
    mock.shutdown().await;
    db.close().await.unwrap();
}

fn named_event(id: &str, name: &str, start: &str, status: u64) -> Value {
    json!({"id":id, "guild_id":"2222", "name":name, "scheduled_start_time":start, "status":status})
}

fn duplicate_id_snapshots() -> Vec<Value> {
    let first = named_event("3000", "First name", "2026-10-01T19:00:00Z", 1);
    let second = named_event("3000", "Second name", "2026-10-02T19:00:00Z", 2);
    vec![
        json!([event("3000"), event("3000")]),
        json!([first.clone(), second.clone()]),
        json!([second, first]),
        json!([event("3001"), event("3000"), event("3000")]),
        json!([event("3000"), event("3001"), event("3002"), event("3000")]),
        json!([event("3000"), event("3000"), event("3000")]),
    ]
}

#[tokio::test]
async fn duplicate_event_ids_never_reach_storage() {
    let snapshots = duplicate_id_snapshots();
    let mock = MockRest::start(
        snapshots
            .iter()
            .cloned()
            .map(|v| ScriptedResponse::json(200, v))
            .collect(),
        ScriptedResponse::status(403),
    )
    .await;
    let pool = poison_pool();
    let (_stop, shutdown) = watch::channel(false);
    for snapshot in &snapshots {
        assert_eq!(
            run_once(
                Kind::Events,
                &pool,
                &executor(&mock),
                "2222",
                &ObservationLane::default(),
                &shutdown
            )
            .await,
            Err(ErrorClass::Rest),
            "{snapshot}"
        );
    }
    assert_eq!(mock.requests().len(), snapshots.len());
    mock.shutdown().await;
    pool.close().await;
}

#[tokio::test]
async fn stop_during_fetch_discards_snapshot_results_without_post_shutdown_publication() {
    let Some(db) = fixture().await else {
        return;
    };
    let pool = db.pool();
    for (index, anomaly) in two_bot_core::RAID_ANOMALIES.iter().enumerate() {
        let (start, _) = two_bot_core::window_bounds(anomaly.start, anomaly.end).unwrap();
        sqlx::query("INSERT INTO members (guild_id, member_id, joined_at, is_bot) VALUES ('2222',$1,$2::timestamptz,FALSE)")
            .bind((9000 + index).to_string()).bind(start).execute(pool).await.unwrap();
    }
    let members = json!([{"user":{"id":"1000","bot":false},"roles":["11"]}]);
    let roles = json!({"roles":[
        {"id":"11","name":"Prospect"}, {"id":"12","name":"Member"}
    ]});
    let mock = MockRest::start(
        vec![
            ScriptedResponse::json(200, members.clone()),
            ScriptedResponse::json(200, roles.clone()),
            ScriptedResponse::json(200, json!([event("3000")])),
        ],
        ScriptedResponse::status(403),
    )
    .await;
    let (_stop, shutdown) = watch::channel(false);
    let observation = Arc::new(ObservationLane::default());
    for kind in [Kind::Counter, Kind::Rank, Kind::Events] {
        run_once(
            kind,
            pool,
            &executor(&mock),
            "2222",
            &observation,
            &shutdown,
        )
        .await
        .unwrap();
    }
    mock.shutdown().await;
    let excluded: Vec<String> = sqlx::query_scalar(
        "SELECT member_id FROM member_exclusions WHERE guild_id='2222' ORDER BY member_id",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        excluded,
        (0..two_bot_core::RAID_ANOMALIES.len())
            .map(|index| (9000 + index).to_string())
            .collect::<Vec<_>>(),
        "baseline must include every seeded raid exclusion"
    );
    assert!(
        !excluded.is_empty(),
        "exclusion preservation must not be vacuous"
    );
    let before = mirror(pool).await;

    for (kind, script, expected_requests) in [
        (
            Kind::Counter,
            vec![ScriptedResponse::json(200, json!([]))],
            1,
        ),
        (
            Kind::Rank,
            vec![
                ScriptedResponse::json(200, members),
                ScriptedResponse::json(200, roles),
            ],
            2,
        ),
        (
            Kind::Events,
            vec![ScriptedResponse::json(200, json!([]))],
            1,
        ),
        (Kind::Events, vec![ScriptedResponse::status(403)], 1),
    ] {
        observation.watch.mark_dirty();
        let (mock, gate) = MockRest::start_gated(script, ScriptedResponse::status(403)).await;
        let (stop, shutdown) = watch::channel(false);
        let mut attempt = {
            let pool = pool.clone();
            let rest = executor(&mock);
            let observation = observation.clone();
            tokio::spawn(async move {
                run_once(kind, &pool, &rest, "2222", &observation, &shutdown).await
            })
        };
        tokio::time::timeout(Duration::from_secs(5), gate.wait_for_request())
            .await
            .expect("the final fetch must reach the response gate");
        assert_eq!(mock.requests().len(), expected_requests);
        assert!(!attempt.is_finished(), "the response is still withheld");
        stop.send_replace(true);
        stop.send_replace(true);
        let cancelled = tokio::time::timeout(Duration::from_secs(5), &mut attempt).await;
        gate.release();
        tokio::time::timeout(Duration::from_secs(5), gate.wait_for_completion())
            .await
            .expect("the released mock handler must finish");
        cancelled
            .expect("shutdown must cancel the fetch before its response is released")
            .unwrap()
            .unwrap();
        assert_eq!(mock.requests().len(), expected_requests);
        assert_eq!(
            mirror(pool).await,
            before,
            "stopped fetch changed the atomic mirrors"
        );
        let next = run_once(
            kind,
            pool,
            &executor(&mock),
            "2222",
            &observation,
            &stop.subscribe(),
        )
        .await;
        assert_eq!(next, Ok(()));
        assert_eq!(
            mock.requests().len(),
            expected_requests,
            "post-stop callbacks do no I/O"
        );
        mock.shutdown().await;
    }
    db.close().await.unwrap();
}

/// Raw response-body cap: 1 MiB.
const SNAPSHOT_BODY_CAP: usize = 1_048_576;

/// Two valid events with an unknown-field pad sized so the served body is
/// exactly `target_len` bytes. Known fields stay in bounds and rows stay far
/// under the row cap, so only the body bound can refuse. Padding hides in an
/// unknown field on purpose: the bound measures RAW body bytes, so a
/// stripped-known-fields measure (which would see ~200 bytes here) must not
/// satisfy it.
fn padded_snapshot_body(target_len: usize) -> Value {
    let mut first = event("3000");
    first["pad"] = json!("");
    let mut body = json!([first, event("3001")]);
    let base_len = body.to_string().len();
    assert!(
        target_len > base_len,
        "target {target_len} must exceed the unpadded body {base_len}"
    );
    body[0]["pad"] = json!("x".repeat(target_len - base_len));
    let wire = body.to_string();
    assert_eq!(
        wire.len(),
        target_len,
        "served body must be exactly the target length"
    );
    body
}

/// Run one Events tick against a single scripted body and a poison pool.
/// Returns the tick outcome plus the mock-side request count.
async fn run_events_tick(body: Value) -> (Result<(), ErrorClass>, usize) {
    let mock = MockRest::start(
        vec![ScriptedResponse::json(200, body)],
        ScriptedResponse::status(403),
    )
    .await;
    let pool = poison_pool();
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

#[tokio::test]
async fn over_cap_body_is_read_failure_and_never_reaches_storage() {
    let body = padded_snapshot_body(SNAPSHOT_BODY_CAP + 1);
    let (outcome, requests) = run_events_tick(body).await;
    assert_eq!(requests, 1, "the tick must fetch before it can refuse");
    assert_eq!(
        outcome,
        Err(ErrorClass::Rest),
        "a 1 MiB + 1 byte body must refuse before storage; reaching the \
         poison pool would surface a database error instead"
    );
}

#[tokio::test]
async fn stale_tick_returns_ok_and_writes_nothing() {
    let Some(db) = fixture().await else {
        return;
    };
    let pool = db.pool();
    let seed = normalize_events(&[raw_event(&event("3000"), "2222").unwrap()]).unwrap();
    replace_events(pool, "2222", "2036-01-01T00:00:00.000Z", &seed)
        .await
        .unwrap();
    let before = mirror(pool).await;
    let mock = MockRest::start(
        vec![ScriptedResponse::json(
            200,
            json!([event("3000"), event("3009")]),
        )],
        ScriptedResponse::status(403),
    )
    .await;
    let (_stop, shutdown) = watch::channel(false);
    assert_eq!(
        run_once(
            Kind::Events,
            pool,
            &executor(&mock),
            "2222",
            &ObservationLane::default(),
            &shutdown
        )
        .await,
        Ok(())
    );
    assert_eq!(mock.requests().len(), 1);
    assert_eq!(
        mirror(pool).await,
        before,
        "stale tick changed rows/timestamps/contract pin"
    );
    mock.shutdown().await;
    db.close().await.unwrap();
}
