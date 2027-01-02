use super::*;

async fn database() -> Option<TestDatabase> {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert!(
            std::env::var("GITHUB_ACTIONS").is_err(),
            "CI must supply the guarded test database"
        );
        eprintln!("SKIP scorecard retry integration: TWO_TEST_DATABASE_URL is not set");
        return None;
    };
    Some(
        TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("create migrated agent-testdb fixture"),
    )
}

async fn saved(pool: &PgPool, guild: &str, week: &str) -> (i32, i64, bool) {
    sqlx::query_as(
        "SELECT attempts, next_attempt_at, completed FROM community_scorecard_attempts
                   WHERE guild_id=$1 AND week_key=$2",
    )
    .bind(guild)
    .bind(week)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn runs(pool: &PgPool, guild: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM community_scorecard_runs WHERE guild_id=$1")
        .bind(guild)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn scorecard_database_failure_then_restart_success_publishes_once() {
    let Some(fixture) = database().await else {
        return;
    };
    let pool = fixture.pool();
    let monday = at("2026-09-28T06:15:00.000Z");
    for (guild, hide_table, restore_table) in [
        (
            "coverage",
            "ALTER TABLE community_stream_heartbeats RENAME TO retry_hidden",
            "ALTER TABLE retry_hidden RENAME TO community_stream_heartbeats",
        ),
        (
            "scoring",
            "ALTER TABLE community_facts RENAME TO retry_hidden",
            "ALTER TABLE retry_hidden RENAME TO community_facts",
        ),
    ] {
        sqlx::query(hide_table).execute(pool).await.unwrap();
        let state = fresh_state(enabled_gates(), 14);
        assert_eq!(
            scorecard_once(pool, guild, &state, monday).await,
            Err(ErrorClass::Database)
        );
        assert_eq!(
            saved(pool, guild, "2026-09-28").await,
            (1, monday + RETRY_DELAY_MS, false)
        );
        sqlx::query(restore_table).execute(pool).await.unwrap();
        let restarted = fresh_state(enabled_gates(), 14);
        scorecard_once(pool, guild, &restarted, monday + RETRY_DELAY_MS - 1)
            .await
            .unwrap();
        assert_eq!(runs(pool, guild).await, 0);
        scorecard_once(pool, guild, &restarted, monday + RETRY_DELAY_MS)
            .await
            .unwrap();
        assert_eq!(runs(pool, guild).await, 1);
        assert_eq!(
            saved(pool, guild, "2026-09-28").await,
            (2, monday + 2 * RETRY_DELAY_MS, true)
        );
        sqlx::query("UPDATE community_scorecard_attempts SET completed=FALSE WHERE guild_id=$1")
            .bind(guild)
            .execute(pool)
            .await
            .unwrap();
        let mut restarted = fresh_state(enabled_gates(), 14);
        restarted.classifier_version = "community-after-restart".to_owned();
        restarted.capture = CaptureSpan::of(monday + 2 * RETRY_DELAY_MS, i64::MAX);
        scorecard_once(pool, guild, &restarted, monday + 2 * RETRY_DELAY_MS)
            .await
            .unwrap();
        scorecard_once(pool, guild, &restarted, at("2026-09-28T06:59:59.999Z"))
            .await
            .unwrap();
        assert_eq!(runs(pool, guild).await, 1);
        assert_eq!(saved(pool, guild, "2026-09-28").await.0, 2);
        assert!(saved(pool, guild, "2026-09-28").await.2);
    }
    fixture.close().await.unwrap();
}

#[tokio::test]
async fn scorecard_three_database_failures_survive_restarts_and_reset_next_week() {
    let Some(fixture) = database().await else {
        return;
    };
    let pool = fixture.pool();
    let monday = at("2026-09-28T06:15:00.000Z");
    sqlx::query("ALTER TABLE community_stream_heartbeats RENAME TO retry_hidden")
        .execute(pool)
        .await
        .unwrap();
    for attempt in 1..=3 {
        let state = fresh_state(enabled_gates(), 14);
        assert_eq!(
            scorecard_once(
                pool,
                "failures",
                &state,
                monday + (i64::from(attempt) - 1) * RETRY_DELAY_MS
            )
            .await,
            Err(ErrorClass::Database)
        );
        assert_eq!(saved(pool, "failures", "2026-09-28").await.0, attempt);
    }
    sqlx::query("ALTER TABLE retry_hidden RENAME TO community_stream_heartbeats")
        .execute(pool)
        .await
        .unwrap();
    let restarted = fresh_state(enabled_gates(), 14);
    for now in [
        monday + 3 * RETRY_DELAY_MS,
        at("2026-09-28T06:59:59.999Z"),
        at("2026-09-28T07:00:00.000Z"),
    ] {
        scorecard_once(pool, "failures", &restarted, now)
            .await
            .unwrap();
    }
    assert_eq!(saved(pool, "failures", "2026-09-28").await.0, 3);
    assert_eq!(runs(pool, "failures").await, 0);
    scorecard_once(pool, "failures", &restarted, monday + 7 * 86_400_000)
        .await
        .unwrap();
    assert_eq!(saved(pool, "failures", "2026-10-05").await.0, 1);
    assert_eq!(runs(pool, "failures").await, 1);
    fixture.close().await.unwrap();
}

#[tokio::test]
async fn scorecard_concurrent_claims_share_one_durable_budget() {
    let Some(fixture) = database().await else {
        return;
    };
    let pool = fixture.pool();
    let monday = at("2026-09-28T06:15:00.000Z");
    let claims = tokio::join!(
        reserve_attempt(pool, "claims", monday),
        reserve_attempt(pool, "claims", monday),
        reserve_attempt(pool, "claims", monday),
        reserve_attempt(pool, "claims", monday),
    );
    assert_eq!(
        [claims.0, claims.1, claims.2, claims.3]
            .into_iter()
            .filter(|claim| claim.as_ref().unwrap().is_some())
            .count(),
        1
    );
    for attempt in 2..=3 {
        assert!(
            reserve_attempt(pool, "claims", monday + (attempt - 1) * RETRY_DELAY_MS)
                .await
                .unwrap()
                .is_some()
        );
    }
    assert!(reserve_attempt(pool, "claims", monday + 3 * RETRY_DELAY_MS)
        .await
        .unwrap()
        .is_none());
    assert_eq!(saved(pool, "claims", "2026-09-28").await.0, 3);
    assert!(
        reserve_attempt(pool, "outside", at("2026-09-28T07:00:00.000Z"))
            .await
            .unwrap()
            .is_none()
    );
    let outside: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM community_scorecard_attempts WHERE guild_id='outside'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(outside, 0, "out-of-window ticks write no attempt marker");
    fixture.close().await.unwrap();
}

#[tokio::test]
async fn scorecard_monday_boot_completes_with_honest_incomplete_coverage() {
    let Some(fixture) = database().await else {
        return;
    };
    let pool = fixture.pool();
    let monday = at("2026-09-28T06:15:00.000Z");
    let mut state = fresh_state(enabled_gates(), 14);
    state.capture = CaptureSpan::of(monday, i64::MAX);
    scorecard_once(pool, "monday-boot", &state, monday)
        .await
        .unwrap();
    let status: String = sqlx::query_scalar(
        "SELECT coverage_state FROM community_scorecard_runs WHERE guild_id='monday-boot'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(status, "incomplete");
    let beats: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM community_stream_heartbeats WHERE guild_id='monday-boot'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(beats, 0, "no fabricated or inverted closed-week coverage");
    scorecard_once(
        pool,
        "monday-boot",
        &fresh_state(enabled_gates(), 14),
        monday + RETRY_DELAY_MS,
    )
    .await
    .unwrap();
    assert_eq!(runs(pool, "monday-boot").await, 1);
    assert_eq!(
        saved(pool, "monday-boot", "2026-09-28").await,
        (1, monday + RETRY_DELAY_MS, true)
    );
    fixture.close().await.unwrap();
}

/// A process whose unbroken stretch is `since` to `stored`.
fn captured(since: &str, stored: &str) -> State {
    let mut state = fresh_state(enabled_gates(), 14);
    state.capture = CaptureSpan::of(at(since), at(stored));
    state
}

async fn tick(pool: &PgPool, guild: &str, state: &State, now: &str) {
    scorecard_once(pool, guild, state, at(now)).await.unwrap();
}

/// Every scored week and its coverage, oldest first.
async fn coverage(pool: &PgPool, guild: &str) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT left(week_start, 10), coverage_state FROM community_scorecard_runs
         WHERE guild_id=$1 ORDER BY week_start",
    )
    .bind(guild)
    .fetch_all(pool)
    .await
    .unwrap()
}

fn week(start: &str, state: &str) -> (String, String) {
    (start.to_owned(), state.to_owned())
}

#[tokio::test]
async fn scorecard_stays_complete_when_the_week_was_captured_before_a_restart() {
    let Some(fixture) = database().await else {
        return;
    };
    let pool = fixture.pool();
    let whole = || captured("2026-09-20T12:00:00.000Z", "2026-09-28T00:00:30.000Z");

    // The bot restarts at 02:00 on Monday, after the week closed.
    tick(pool, "restart", &whole(), "2026-09-28T00:01:00.000Z").await;
    assert_eq!(runs(pool, "restart").await, 0, "scoring waits for 06:15");
    let next = captured("2026-09-28T02:00:00.000Z", "2026-09-28T06:14:00.000Z");
    tick(pool, "restart", &next, "2026-09-28T06:15:00.000Z").await;
    assert_eq!(
        coverage(pool, "restart").await,
        [week("2026-09-21", "complete")]
    );

    // Two copies overlap. The newer one saves after or before the older one,
    // then scores the week.
    for (guild, newer_first) in [("newer-last", false), ("newer-first", true)] {
        let newer = captured("2026-09-23T09:00:00.000Z", "2026-10-05T00:00:30.000Z");
        if newer_first {
            tick(pool, guild, &newer, "2026-09-28T00:01:00.000Z").await;
        }
        tick(pool, guild, &whole(), "2026-09-28T00:02:00.000Z").await;
        tick(pool, guild, &newer, "2026-09-28T06:15:00.000Z").await;
        // The older copy's stretch says nothing about the week after it.
        tick(pool, guild, &newer, "2026-10-05T06:15:00.000Z").await;
        assert_eq!(
            coverage(pool, guild).await,
            [
                week("2026-09-21", "complete"),
                week("2026-09-28", "complete")
            ],
            "{guild}"
        );
    }
    fixture.close().await.unwrap();
}

#[tokio::test]
async fn scorecard_stays_incomplete_without_one_unbroken_stretch() {
    let Some(fixture) = database().await else {
        return;
    };
    let pool = fixture.pool();
    let monday = "2026-09-28T06:15:00.000Z";
    for (guild, stretches) in [
        (
            "first-midweek-start",
            vec![("2026-09-23T09:00:00.000Z", "2026-09-28T06:14:00.000Z")],
        ),
        // Still running, but nothing was stored after Thursday.
        (
            "collection-stopped",
            vec![("2026-09-20T12:00:00.000Z", "2026-09-24T12:00:00.000Z")],
        ),
        // The two stretches touch, but nothing shows that no event fell between.
        (
            "restart-midweek",
            vec![
                ("2026-09-20T12:00:00.000Z", "2026-09-24T12:00:00.000Z"),
                ("2026-09-24T12:00:00.000Z", "2026-09-28T06:14:00.000Z"),
            ],
        ),
        // The older copy stopped before the week closed.
        (
            "overlap-midweek",
            vec![
                ("2026-09-20T12:00:00.000Z", "2026-09-27T12:00:00.000Z"),
                ("2026-09-23T09:00:00.000Z", "2026-09-28T06:14:00.000Z"),
            ],
        ),
    ] {
        let mut last = None;
        for (since, stored) in stretches {
            let state = captured(since, stored);
            tick(pool, guild, &state, "2026-09-28T00:01:00.000Z").await;
            last = Some(state);
        }
        tick(pool, guild, &last.unwrap(), monday).await;
        assert_eq!(
            coverage(pool, guild).await,
            [week("2026-09-21", "incomplete")],
            "{guild}"
        );
    }

    // A process that ran all week lost its Discord session on Thursday.
    let state = captured("2026-09-20T12:00:00.000Z", "2026-09-24T12:00:00.000Z");
    state
        .capture
        .received(at("2026-09-24T12:00:05.000Z"), true, false);
    state.capture.stored(at("2026-09-28T06:14:00.000Z"));
    tick(pool, "session-lost", &state, monday).await;
    assert_eq!(
        coverage(pool, "session-lost").await,
        [week("2026-09-21", "incomplete")]
    );

    // Eight weeks with a deploy every noon. Each one opens a new Discord
    // session, so no week has one unbroken stretch.
    for day in 0..57 {
        let boot = at("2026-09-20T12:00:00.000Z") + day * 86_400_000;
        let mut state = fresh_state(enabled_gates(), 14);
        state.capture = CaptureSpan::of(boot, boot + 86_400_000);
        for now in [boot + 12 * 3_600_000 + 60_000, boot + 65_700_000] {
            scorecard_once(pool, "daily", &state, now).await.unwrap();
        }
    }
    let daily = coverage(pool, "daily").await;
    assert_eq!(daily.len(), 9);
    assert!(daily.iter().all(|(_, state)| state == "incomplete"));
    fixture.close().await.unwrap();
}
