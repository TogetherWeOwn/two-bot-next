//! Website-contract jobs acceptance (TOG-10090).
//!
//! End-to-end over agent-testdb only, never production: cutover migrations
//! 0001 (funnel) + 0300 (contract tables), then the store writes, then the
//! `web_v1` views return legacy-shaped rows.
//!
//! Requires `TWO_TEST_DATABASE_URL` naming a disposable test bootstrap.
//! Each test gets a unique database with the complete migrations, so parallel
//! tests and invocations cannot collide or reset the bootstrap.
//!
//!mirrors the legacy acceptance in `test/unit.communitysnapshots.test.ts` and
//! `test/unit.scheduledevents.test.ts`:
//! - single-flight per job ([`JobGate`])
//! - atomic mirror swap (empty response deletes the last event; failed read
//!   leaves the snapshot)
//! - raid-window skip (ungrounded history publishes nothing; grounded raids
//!   leave the denominator and the `members` view)
//! - `web_v1` views return legacy-shaped rows.
//! - funnel views count leavers and projection-less joins without placeholders
//! - upcoming/next serve scheduled+active only, as UTC millis instants
//! - contract_meta pins the implemented version (bump on any shape change).

#![cfg(feature = "db")]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use sqlx::{Pool, Postgres};
use two_bot_core::{
    apply_web_contract, build_community_snapshot, match_rank_roles, normalize_events,
    read_raid_windows, replace_events, upsert_event, write_counter, write_rank_snapshot,
    CommunitySnapshot, EventStatus, JobGate, Observed, RankKey, RankRole, RawScheduledEvent,
    RosterMember, ScheduledEvent, WebsiteStoreError, WEB_CONTRACT_VERSION, WEB_CONTRACT_VIEWS,
};
use two_bot_testsupport::{guard_database_url, TestDatabase};

#[path = "website_contract/member_ranks.rs"]
mod member_ranks;
#[path = "website_contract/voice_heat.rs"]
mod voice_heat;
#[path = "website_contract/voice_seeding.rs"]
mod voice_seeding;

#[path = "website_contract/rank_order.rs"]
mod rank_order;

const GUILD: &str = "326474832151838730";
const OBSERVED_AT: &str = "2026-08-25T20:00:00.000Z";

/// Publish a count that was read at `at`.
async fn count(
    pool: &Pool<Postgres>,
    guild: &str,
    at: &str,
    humans: i32,
) -> Result<(), WebsiteStoreError> {
    write_counter(pool, guild, &Observed::at_for_test(at, humans), at).await
}

/// Publish ranks that were read at `at`.
async fn rank(
    pool: &Pool<Postgres>,
    guild: &str,
    at: &str,
    snapshot: &CommunitySnapshot,
) -> Result<(), WebsiteStoreError> {
    write_rank_snapshot(
        pool,
        guild,
        &Observed::at_for_test(at, snapshot.clone()),
        at,
    )
    .await
}

async fn connect() -> TestDatabase {
    let url = std::env::var("TWO_TEST_DATABASE_URL")
        .expect("TWO_TEST_DATABASE_URL is required (disposable test bootstrap)");
    let fixture = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("create migrated test database");
    apply_web_contract(fixture.pool())
        .await
        .expect("apply web_v1 views");
    fixture
}

#[test]
fn reset_guard_allows_only_parsed_test_container_and_scratch_database() {
    for url in [
        "postgres://agent_test:@agent-testdb:5432/two_bot_test_tog10090",
        "postgresql://agent_test:@agent-testdb:5432/two_bot_test_tog10090_guard",
    ] {
        assert!(guard_database_url(url).is_ok());
    }
    for url in [
        "postgres://user@production/two_bot",
        "postgres://test_runner@production/real_data",
        "postgres://agent_test:@production/two_bot_test_tog10090",
        "postgres://agent_test:@agent-testdb/real_data",
        "postgres://agent_test:@agent-testdb/test",
        "postgres://agent_test:@agent-testdb/postgres",
        "postgres://agent_test:@agent-testdb/two_bot_test_tog10090_",
        "postgres://agent_test:@agent-testdb/two_bot_test_tog10090-unsafe",
        "postgres://agent_test:@agent-testdb:5433/two_bot_test_tog10090",
        "postgres://agent_test:@agent-testdb.example/two_bot_test_tog10090",
        "postgres://agent_test:@agent-testdb/two_bot_test_tog10090?host=production",
        "postgres://agent_test:@agent-testdb/two_bot_test_tog10090?hostaddr=127.0.0.1",
        "postgres://agent_test:@agent-testdb/two_bot_test_tog10090?options=-csearch_path=test",
        "postgres://agent_test:@production/real_data?application_name=test",
        "postgres://agent_test:@%2Fvar%2Frun%2Fpostgresql/two_bot_test_tog10090",
        "postgres://agent_test:unexpected@agent-testdb/two_bot_test_tog10090",
        "postgresql://agent_test@agent-testdb:5432/two_bot_test_tog10090_guard",
        "postgres://agent_test:@agent-testdb/two_bot_test_tog10090#test",
        "postgres://agent_test:@agent-testdb/",
        "postgres://agent-testdb/two_bot_test_tog10090",
        "not a URL",
    ] {
        assert!(guard_database_url(url).is_err(), "unsafe target accepted");
    }
}

fn role_ids() -> std::collections::HashMap<RankKey, String> {
    RankKey::ALL
        .into_iter()
        .map(|k| (k, format!("role-{}", k.key())))
        .collect()
}

fn ladder() -> Vec<RankRole> {
    let ids = role_ids();
    RankKey::ALL
        .into_iter()
        .map(|key| RankRole {
            key,
            role_id: ids[&key].clone(),
        })
        .collect()
}

fn ladder_names() -> Vec<(String, String)> {
    ladder()
        .iter()
        .map(|r| (r.role_id.clone(), r.key.label().to_owned()))
        .collect()
}

fn member(id: &str, held: &[RankKey], bot: bool) -> RosterMember {
    let ids = role_ids();
    RosterMember {
        user_id: id.to_owned(),
        is_bot: bot,
        roles: held.iter().map(|k| ids[k].clone()).collect(),
    }
}

/// Ground every raid window with one present, never-active join.
async fn ground_raids(pool: &Pool<Postgres>) {
    use two_bot_core::{window_bounds, RAID_ANOMALIES};
    for (i, anomaly) in RAID_ANOMALIES.iter().enumerate() {
        let (from, _) = window_bounds(anomaly.start, anomaly.end).expect("static bounds");
        sqlx::query(
            "INSERT INTO members (guild_id, member_id, joined_at, is_bot)
             VALUES ($1, $2, $3::timestamptz, FALSE)",
        )
        .bind(GUILD)
        .bind(format!("raid-{i}"))
        .bind(&from)
        .execute(pool)
        .await
        .expect("ground raid window");
    }
}

async fn read_counter(pool: &Pool<Postgres>) -> Option<(Option<i32>, Option<String>)> {
    sqlx::query_as(
        "SELECT human_member_count, human_member_count_at FROM guild_counters WHERE guild_id = $1",
    )
    .bind(GUILD)
    .fetch_optional(pool)
    .await
    .expect("read counter")
}

/// ISO-8601 UTC millis `hours` from now (negative = past).
fn offset_iso_hours(hours: i64) -> String {
    let t = time::OffsetDateTime::now_utc() + time::Duration::hours(hours);
    format_iso_utc(t)
}

/// ISO-8601 UTC millis `days` in the future (stays inside the views'
/// 24h / 90d freshness windows, unlike the fixed OBSERVED_AT fixture).
fn future_iso(days: i64) -> String {
    offset_iso_hours(days * 24)
}

fn format_iso_utc(t: time::OffsetDateTime) -> String {
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        t.year(),
        u8::from(t.month()),
        t.day(),
        t.hour(),
        t.minute(),
        t.second(),
        t.nanosecond() / 1_000_000
    )
}

fn raw_event(id: &str, start: &str, status: i64) -> RawScheduledEvent {
    RawScheduledEvent {
        id: Some(id.to_owned()),
        name: Some(format!("Event {id}")),
        scheduled_start_time: Some(start.to_owned()),
        scheduled_end_time: None,
        channel_id: Some("voice-1".to_owned()),
        description: None,
        status: Some(status),
    }
}

#[tokio::test]
async fn contract_refuses_a_missing_or_unsafe_current_schema_before_ddl() {
    let fixture = connect().await;
    let public = fixture.pool().clone();
    sqlx::raw_sql(
        "DROP SCHEMA IF EXISTS tog10090_missing CASCADE;
         DROP SCHEMA IF EXISTS \"tog10090-unsafe\" CASCADE;
         CREATE SCHEMA \"tog10090-unsafe\";",
    )
    .execute(&public)
    .await
    .expect("prepare unsafe and absent scratch schemas");
    for schema in ["tog10090_missing", "\"tog10090-unsafe\""] {
        let pool = fixture
            .pool_with_search_path(schema)
            .await
            .expect("scratch pool");
        let error = apply_web_contract(&pool).await.expect_err("refuse schema");
        assert!(matches!(error, sqlx::Error::Configuration(_)));
        pool.close().await;
    }
    let namespaced_contracts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_namespace
         WHERE nspname IN ('tog10090_missing_web_v1', 'tog10090-unsafe_web_v1')",
    )
    .fetch_one(&public)
    .await
    .expect("no unsafe contracts");
    assert_eq!(namespaced_contracts, 0);
    let public_views: i64 =
        sqlx::query_scalar("SELECT count(*) FROM pg_views WHERE schemaname = 'web_v1'")
            .fetch_one(&public)
            .await
            .expect("public preserved");
    assert_eq!(public_views, WEB_CONTRACT_VIEWS.len() as i64);
    sqlx::raw_sql("DROP SCHEMA \"tog10090-unsafe\" CASCADE;")
        .execute(&public)
        .await
        .expect("cleanup unsafe scratch schema");
    fixture.close().await.expect("drop test database");
}

#[tokio::test]
async fn counter_tick_rolls_back_both_upserts_when_metadata_pin_fails() {
    let fixture = connect().await;
    let pool = fixture.pool();
    let rejected_guild = "rejected-guild";
    count(pool, rejected_guild, OBSERVED_AT, 4)
        .await
        .expect("seed both counter rows");
    count(pool, GUILD, OBSERVED_AT, 2)
        .await
        .expect("pin metadata to another guild");
    sqlx::query(
        "ALTER TABLE web_contract_meta ADD CONSTRAINT test_counter_pin
         CHECK (guild_id <> 'rejected-guild')",
    )
    .execute(pool)
    .await
    .expect("reject the next metadata pin");

    let error = count(pool, rejected_guild, "2026-08-25T20:01:00.000Z", 9)
        .await
        .expect_err("failed metadata pin rejects the whole write");
    let WebsiteStoreError::Db(error) = error else {
        panic!("expected a database error, got {error}");
    };
    assert_eq!(
        error.as_database_error().and_then(|err| err.constraint()),
        Some("test_counter_pin"),
    );

    let rows: Vec<(i32, String)> = sqlx::query_as(
        "SELECT human_member_count, human_member_count_at FROM counter_snapshots WHERE guild_id = $1
         UNION ALL
         SELECT human_member_count, human_member_count_at FROM guild_counters WHERE guild_id = $1",
    )
    .bind(rejected_guild)
    .fetch_all(pool)
    .await
    .expect("read both counter rows after failure");
    assert_eq!(rows, vec![(4, OBSERVED_AT.to_owned()); 2]);
    let pinned_guild: String =
        sqlx::query_scalar("SELECT guild_id FROM web_contract_meta WHERE singleton = TRUE")
            .fetch_one(pool)
            .await
            .expect("read metadata pin after failure");
    assert_eq!(pinned_guild, GUILD);

    fixture.close().await.expect("drop test database");
}

#[tokio::test]
async fn rank_tick_writes_ladder_ranks_and_exclusions_atomically() {
    let fixture = connect().await;
    let pool = fixture.pool().clone();
    ground_raids(&pool).await;

    let windows = read_raid_windows(&pool, GUILD)
        .await
        .expect("read")
        .expect("grounded");
    let all: Vec<RankKey> = RankKey::ALL.into();
    let members = vec![
        member("prospect", &[RankKey::Prospect], false),
        member("member", &[RankKey::Member], false),
        member("none", &[], false),
        member("raid-0", &all, false),
        member("raid-1", &all, false),
        member("raid-2", &all, false),
    ];
    let matched = match_rank_roles(&ladder_names()).expect("ladder matches");
    let snapshot = build_community_snapshot(&members, &matched, &windows).expect("snapshot");
    assert_eq!(snapshot.human_member_count, 3);
    assert_eq!(snapshot.ranked_member_count, 2);

    // A five-rank snapshot published before the ladder shrank.
    sqlx::query(
        "INSERT INTO rank_snapshots (guild_id, rank_key, member_count, holders_count, snapshot_at)
         VALUES ($1, 'soldier', 4, 5, $2)",
    )
    .bind(GUILD)
    .bind(future_iso(0))
    .execute(&pool)
    .await
    .expect("seed retired rank");

    let gate = JobGate::default();
    let _guard = gate.try_acquire().expect("acquire");
    rank(&pool, GUILD, OBSERVED_AT, &snapshot)
        .await
        .expect("write rank snapshot");

    let ranks: Vec<(String, Option<i32>, Option<i32>)> = sqlx::query_as(
        "SELECT rank_key, member_count, holders_count FROM rank_snapshots ORDER BY rank_key",
    )
    .fetch_all(&pool)
    .await
    .expect("rank rows");
    assert_eq!(
        ranks,
        [
            ("member".to_owned(), Some(1), Some(1)),
            ("prospect".to_owned(), Some(1), Some(1)),
            ("soldier".to_owned(), Some(4), Some(5)),
        ],
        "a Member without Prospect is published and the retired row is untouched"
    );

    let member_rows: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT member_id, rank_key FROM member_ranks ORDER BY member_id")
            .fetch_all(&pool)
            .await
            .expect("member ranks");
    assert_eq!(
        member_rows,
        vec![
            ("member".to_owned(), Some("member".to_owned())),
            ("none".to_owned(), None),
            ("prospect".to_owned(), Some("prospect".to_owned())),
        ]
    );

    let mut exclusions: Vec<String> = sqlx::query_as::<_, (String,)>(
        "SELECT member_id FROM member_exclusions ORDER BY member_id",
    )
    .fetch_all(&pool)
    .await
    .expect("exclusions")
    .into_iter()
    .map(|(m,)| m)
    .collect();
    exclusions.sort();
    assert_eq!(exclusions, vec!["raid-0", "raid-1", "raid-2"]);

    let (count, _) = read_counter(&pool).await.expect("counter row");
    assert_eq!(count, Some(3));

    let rank_view: Vec<(String, Option<i32>)> =
        sqlx::query_as("SELECT rank_key, member_count FROM web_v1.rank_counts")
            .fetch_all(&pool)
            .await
            .expect("rank_counts");
    let keys: Vec<&str> = rank_view.iter().map(|(key, _)| key.as_str()).collect();
    assert_eq!(keys, ["prospect", "member"], "retired ranks are not public");
    assert!(
        rank_view.iter().all(|(_, c)| c.is_none()),
        "stale snapshot ages out"
    );
    let fresh_at = future_iso(0);
    rank(&pool, GUILD, &fresh_at, &snapshot)
        .await
        .expect("fresh rank write");
    let rank_view: Vec<(String, Option<i32>)> =
        sqlx::query_as("SELECT rank_key, member_count FROM web_v1.rank_counts")
            .fetch_all(&pool)
            .await
            .expect("rank_counts fresh");
    let prospect = rank_view
        .iter()
        .find(|(k, _)| k == "prospect")
        .expect("prospect");
    assert_eq!(prospect.1, Some(1));

    for (id, bot) in [
        ("prospect", false),
        ("member", false),
        ("none", false),
        ("bot-1", true),
    ] {
        sqlx::query("INSERT INTO members (guild_id, member_id, is_bot) VALUES ($1, $2, $3)")
            .bind(GUILD)
            .bind(id)
            .bind(bot)
            .execute(&pool)
            .await
            .expect("seed member");
    }
    let view_members: Vec<String> =
        sqlx::query_as::<_, (String,)>("SELECT member_id FROM web_v1.members")
            .fetch_all(&pool)
            .await
            .expect("members view")
            .into_iter()
            .map(|(m,)| m)
            .collect();
    assert!(!view_members.contains(&"bot-1".to_owned()), "bots hidden");
    assert!(
        !view_members.iter().any(|m| m.starts_with("raid-")),
        "raid accounts hidden"
    );
    assert!(view_members.contains(&"prospect".to_owned()));

    let ladder_view: Vec<(String,)> =
        sqlx::query_as("SELECT rank_key FROM web_v1.rank_ladder ORDER BY rank_key")
            .fetch_all(&pool)
            .await
            .expect("rank_ladder view");
    assert_eq!(
        ladder_view,
        [("member".to_owned(),), ("prospect".to_owned(),)]
    );
    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM rank_ladder")
        .fetch_one(&pool)
        .await
        .expect("stored ladder");
    assert_eq!(stored, 5, "the ladder table keeps its retired rows");

    // Before the first two-rank tick the cache can still hold a retired key.
    sqlx::query("UPDATE member_ranks SET rank_key = 'soldier' WHERE member_id = 'member'")
        .execute(&pool)
        .await
        .expect("seed retired member rank");
    let member_ranks: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT member_id, rank_key FROM web_v1.members ORDER BY member_id")
            .fetch_all(&pool)
            .await
            .expect("member ranks view");
    assert!(member_ranks.contains(&("member".to_owned(), None)));
    assert!(member_ranks.contains(&("prospect".to_owned(), Some("prospect".to_owned()))));

    fixture.close().await.expect("drop test database");
}

#[tokio::test]
async fn more_ranked_members_than_humans_is_a_finding_and_writes_nothing() {
    let fixture = connect().await;
    let pool = fixture.pool().clone();
    ground_raids(&pool).await;

    let windows = read_raid_windows(&pool, GUILD)
        .await
        .expect("read")
        .expect("grounded");
    let members = vec![member("prospect", &[RankKey::Prospect], false)];
    let matched = match_rank_roles(&ladder_names()).expect("ladder");
    let mut snapshot = build_community_snapshot(&members, &matched, &windows).expect("snapshot");
    snapshot.ranked_member_count = 2;

    let err = rank(&pool, GUILD, OBSERVED_AT, &snapshot)
        .await
        .expect_err("impossible counts refused");
    assert!(matches!(
        err,
        WebsiteStoreError::Invariant {
            ranked: 2,
            humans: 1
        }
    ));

    let ranks: Vec<(String,)> = sqlx::query_as("SELECT rank_key FROM rank_snapshots")
        .fetch_all(&pool)
        .await
        .expect("no rank rows");
    assert!(ranks.is_empty());
    assert!(read_counter(&pool).await.is_none());

    fixture.close().await.expect("drop test database");
}

#[tokio::test]
async fn events_mirror_swaps_atomically_and_keeps_last_good_on_failure() {
    let fixture = connect().await;
    let pool = fixture.pool().clone();

    let gate = JobGate::default();

    let seed_start = future_iso(7);
    let seed = normalize_events(&[raw_event("old", &seed_start, 1)]).expect("seed normalizes");
    {
        let _guard = gate.try_acquire().expect("acquire");
        replace_events(&pool, GUILD, OBSERVED_AT, &seed)
            .await
            .expect("seed mirror");
    }

    let next = normalize_events(&[raw_event("event-1", "2026-09-06T18:30:00+01:00", 1)])
        .expect("next normalizes");
    assert_eq!(next[0].starts_at, "2026-09-06T17:30:00.000Z");
    {
        let _guard = gate.try_acquire().expect("acquire");
        replace_events(&pool, GUILD, OBSERVED_AT, &next)
            .await
            .expect("swap mirror");
    }
    let ids: Vec<String> =
        sqlx::query_as::<_, (String,)>("SELECT event_id FROM scheduled_events ORDER BY event_id")
            .fetch_all(&pool)
            .await
            .expect("mirror rows")
            .into_iter()
            .map(|(id,)| id)
            .collect();
    assert_eq!(ids, vec!["event-1".to_owned()]);

    const EMPTIED_AT: &str = "2026-08-25T20:00:01.000Z";
    {
        let _guard = gate.try_acquire().expect("acquire");
        replace_events(&pool, GUILD, EMPTIED_AT, &[])
            .await
            .expect("empty swap");
    }
    let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM scheduled_events")
        .fetch_one(&pool)
        .await
        .expect("count");
    assert_eq!(count.0, 0);

    const RESEEDED_AT: &str = "2026-08-25T20:00:02.000Z";
    {
        let _guard = gate.try_acquire().expect("acquire");
        replace_events(&pool, GUILD, RESEEDED_AT, &seed)
            .await
            .expect("reseed");
    }
    assert!(
        normalize_events(&[
            raw_event("good", "2026-09-06T18:00:00.000Z", 1),
            RawScheduledEvent {
                scheduled_start_time: None,
                scheduled_end_time: None,
                ..raw_event("bad", "2026-09-06T18:00:00.000Z", 1)
            },
        ])
        .is_none(),
        "one malformed event rejects the snapshot"
    );
    for malformed_start in ["2026-09-06T18:00:00+0é0", "2026-09-06T18:00:00.123.extraZ"] {
        let response = [
            raw_event("good", "2026-09-06T18:00:00.000Z", 1),
            raw_event("bad", malformed_start, 1),
        ];
        let _guard = gate.try_acquire().expect("acquire");
        if let Some(events) = normalize_events(&response) {
            replace_events(&pool, GUILD, OBSERVED_AT, &events)
                .await
                .expect("swap validated response");
            panic!("malformed timestamp accepted: {malformed_start}");
        }
    }
    let ids: Vec<String> = sqlx::query_as::<_, (String,)>("SELECT event_id FROM scheduled_events")
        .fetch_all(&pool)
        .await
        .expect("kept rows")
        .into_iter()
        .map(|(id,)| id)
        .collect();
    assert_eq!(ids, vec!["old".to_owned()]);

    type UpcomingRow = (String, String, String, Option<String>, Option<String>);
    let upcoming: Vec<UpcomingRow> = sqlx::query_as(
        "SELECT event_id, name, starts_at, channel_id, description FROM web_v1.upcoming_events",
    )
    .fetch_all(&pool)
    .await
    .expect("upcoming view");
    assert_eq!(upcoming.len(), 1);
    assert_eq!(upcoming[0].0, "old");
    let next_row: Option<(String,)> = sqlx::query_as("SELECT event_id FROM web_v1.next_event")
        .fetch_optional(&pool)
        .await
        .expect("next view");
    assert_eq!(next_row.map(|(id,)| id), Some("old".to_owned()));

    fixture.close().await.expect("drop test database");
}

/// Presence spans are guild-scoped through the event mirror: when a swap
/// drops an event, its spans must go in the same transaction, or member
/// erasure and the guild purge can no longer select them.
#[tokio::test]
async fn events_mirror_swap_deletes_presence_for_removed_events() {
    let fixture = connect().await;
    let pool = fixture.pool().clone();

    let seed = normalize_events(&[
        raw_event("ev-keep", "2026-09-06T18:00:00.000Z", 1),
        raw_event("ev-drop", "2026-09-06T18:00:00.000Z", 1),
    ])
    .expect("seed normalizes");
    replace_events(&pool, GUILD, OBSERVED_AT, &seed)
        .await
        .expect("seed mirror");
    for event in ["ev-keep", "ev-drop"] {
        sqlx::query(
            "INSERT INTO event_voice_presence (event_id, instance, user_id, joined_at, left_at)
             VALUES ($1, '2026-09-06T18:00:00Z', '3201', NOW(), NULL)",
        )
        .bind(event)
        .execute(&pool)
        .await
        .expect("seed presence spans");
    }

    let next = normalize_events(&[raw_event("ev-keep", "2026-09-06T18:00:00.000Z", 1)])
        .expect("next normalizes");
    replace_events(&pool, GUILD, OBSERVED_AT, &next)
        .await
        .expect("swap mirror");

    let remaining: Vec<(String,)> =
        sqlx::query_as("SELECT event_id FROM event_voice_presence ORDER BY event_id")
            .fetch_all(&pool)
            .await
            .expect("presence rows");
    assert_eq!(
        remaining,
        vec![("ev-keep".to_owned(),)],
        "presence for the dropped event must go with its mirror row"
    );

    fixture.close().await.expect("drop test database");
}

/// Mirror ordering (TOG-20273): poller snapshots and mutation single-row
/// writes share last-observed-wins on `updated_at`. A snapshot taken before a
/// mutation leaves the newer mutation row in place; a stale mutation write
/// cannot overwrite a newer row; a newer snapshot still deletes an event the
/// poller observed as gone. Equal timestamps still apply (idempotent
/// re-application at the same instant).
#[tokio::test]
async fn event_mirror_keeps_newer_rows_across_mutation_and_poller_writes() {
    let fixture = connect().await;
    let pool = fixture.pool().clone();

    const T0: &str = "2026-08-25T19:55:00.000Z";
    const T1: &str = "2026-08-25T20:00:00.000Z";
    const T2: &str = "2026-08-25T20:05:00.000Z";
    const T3: &str = "2026-08-25T20:10:00.000Z";

    fn mirror_event(id: &str, name: &str, status: EventStatus) -> ScheduledEvent {
        ScheduledEvent {
            id: id.to_owned(),
            name: name.to_owned(),
            starts_at: "2026-09-06T17:30:00.000Z".to_owned(),
            ends_at: None,
            channel_id: Some("voice-1".to_owned()),
            description: None,
            status,
        }
    }

    async fn mirror_row(pool: &Pool<Postgres>, event_id: &str) -> Option<(String, String, String)> {
        sqlx::query_as::<_, (String, String, String)>(
            "SELECT name, status, updated_at FROM scheduled_events
              WHERE guild_id = $1 AND event_id = $2",
        )
        .bind(GUILD)
        .bind(event_id)
        .fetch_optional(pool)
        .await
        .expect("read mirror row")
    }

    replace_events(
        &pool,
        GUILD,
        T1,
        &[
            mirror_event("a", "A poller", EventStatus::Scheduled),
            mirror_event("b", "B poller", EventStatus::Scheduled),
        ],
    )
    .await
    .expect("seed snapshot");

    upsert_event(
        &pool,
        GUILD,
        T2,
        &mirror_event("a", "A mutation", EventStatus::Active),
    )
    .await
    .expect("mutation applies");
    assert_eq!(
        mirror_row(&pool, "a").await,
        Some(("A mutation".to_owned(), "active".to_owned(), T2.to_owned()))
    );

    upsert_event(
        &pool,
        GUILD,
        T1,
        &mirror_event("a", "A stale", EventStatus::Scheduled),
    )
    .await
    .expect("stale mutation is a no-op");
    assert_eq!(
        mirror_row(&pool, "a").await,
        Some(("A mutation".to_owned(), "active".to_owned(), T2.to_owned())),
        "stale mutation must not overwrite the newer row"
    );

    replace_events(
        &pool,
        GUILD,
        T1,
        &[
            mirror_event("a", "A poller", EventStatus::Scheduled),
            mirror_event("b", "B poller", EventStatus::Scheduled),
        ],
    )
    .await
    .expect("stale snapshot");
    assert_eq!(
        mirror_row(&pool, "a").await,
        Some(("A mutation".to_owned(), "active".to_owned(), T2.to_owned())),
        "stale snapshot must not overwrite the newer mutation row"
    );
    assert_eq!(
        mirror_row(&pool, "b").await,
        Some(("B poller".to_owned(), "scheduled".to_owned(), T1.to_owned()))
    );

    upsert_event(
        &pool,
        GUILD,
        T2,
        &mirror_event("a", "A mutation again", EventStatus::Active),
    )
    .await
    .expect("same-instant mutation applies");
    upsert_event(
        &pool,
        GUILD,
        T2,
        &mirror_event("b", "B mutation", EventStatus::Completed),
    )
    .await
    .expect("newer mutation applies");
    assert_eq!(
        mirror_row(&pool, "a").await,
        Some((
            "A mutation again".to_owned(),
            "active".to_owned(),
            T2.to_owned()
        ))
    );
    assert_eq!(
        mirror_row(&pool, "b").await,
        Some((
            "B mutation".to_owned(),
            "completed".to_owned(),
            T2.to_owned()
        ))
    );

    replace_events(
        &pool,
        GUILD,
        T0,
        &[mirror_event("a", "A ancient", EventStatus::Scheduled)],
    )
    .await
    .expect("older snapshot");
    assert_eq!(
        mirror_row(&pool, "a").await,
        Some((
            "A mutation again".to_owned(),
            "active".to_owned(),
            T2.to_owned()
        )),
        "older snapshot must spare the newer row"
    );
    assert_eq!(
        mirror_row(&pool, "b").await,
        Some((
            "B mutation".to_owned(),
            "completed".to_owned(),
            T2.to_owned()
        )),
        "older snapshot must not delete the newer row"
    );

    replace_events(
        &pool,
        GUILD,
        T3,
        &[mirror_event("a", "A fresh", EventStatus::Scheduled)],
    )
    .await
    .expect("newer snapshot");
    assert_eq!(
        mirror_row(&pool, "a").await,
        Some(("A fresh".to_owned(), "scheduled".to_owned(), T3.to_owned()))
    );
    assert_eq!(mirror_row(&pool, "b").await, None);

    fixture.close().await.expect("drop test database");
}

/// Seed one funnel `events` row (mirrors the cutover `record_event` column
/// list; `occurred_at` binds as text and casts to timestamptz).
async fn seed_funnel_event(
    pool: &Pool<Postgres>,
    event_type: &str,
    member_id: &str,
    occurred_at: &str,
    source: &str,
    key: &str,
) {
    sqlx::query(
        "INSERT INTO events (event_type, member_id, guild_id, occurred_at, source, metadata, idempotency_key)
         VALUES ($1, $2, $3, $4::timestamptz, $5, NULL, $6)",
    )
    .bind(event_type)
    .bind(member_id)
    .bind(GUILD)
    .bind(occurred_at)
    .bind(source)
    .bind(key)
    .execute(pool)
    .await
    .expect("seed funnel event");
}

/// Seed one `members` projection row. `left_at` None = current member.
async fn seed_member(pool: &Pool<Postgres>, member_id: &str, bot: bool, left_at: Option<&str>) {
    sqlx::query(
        "INSERT INTO members (guild_id, member_id, joined_at, left_at, is_bot)
         VALUES ($1, $2, '2026-09-20T12:00:00.000Z'::timestamptz, $3::timestamptz, $4)",
    )
    .bind(GUILD)
    .bind(member_id)
    .bind(left_at)
    .bind(bot)
    .execute(pool)
    .await
    .expect("seed member");
}

#[tokio::test]
async fn funnel_views_count_leavers_without_inventing_placeholders() {
    let fixture = connect().await;
    let pool = fixture.pool().clone();

    seed_member(&pool, "m1", false, Some("2026-09-21T18:00:00.000Z")).await;
    seed_member(&pool, "m2", false, Some("2026-09-20T18:00:00.000Z")).await;
    seed_member(&pool, "bot1", true, None).await;

    let day_a = "2026-09-20";
    let day_b = "2026-09-21";
    seed_funnel_event(
        &pool,
        "member_join",
        "m1",
        "2026-09-20T12:00:00.000Z",
        "abc123",
        "tog11721-k1",
    )
    .await;
    seed_funnel_event(
        &pool,
        "member_join",
        "m2",
        "2026-09-20T12:05:00.000Z",
        "abc123",
        "tog11721-k2",
    )
    .await;
    seed_funnel_event(
        &pool,
        "member_join",
        "m3",
        "2026-09-20T12:10:00.000Z",
        "unknown",
        "tog11721-k3",
    )
    .await;
    seed_funnel_event(
        &pool,
        "member_join",
        "bot1",
        "2026-09-20T12:15:00.000Z",
        "abc123",
        "tog11721-k7",
    )
    .await;
    seed_funnel_event(
        &pool,
        "member_leave",
        "m2",
        "2026-09-20T18:00:00.000Z",
        "abc123",
        "tog11721-k4",
    )
    .await;
    seed_funnel_event(
        &pool,
        "first_message",
        "m1",
        "2026-09-20T13:00:00.000Z",
        "abc123",
        "tog11721-k5",
    )
    .await;
    seed_funnel_event(
        &pool,
        "first_voice_session",
        "m1",
        "2026-09-20T14:00:00.000Z",
        "abc123",
        "tog11721-k6",
    )
    .await;
    seed_funnel_event(
        &pool,
        "member_join",
        "m4",
        "2026-09-21T12:00:00.000Z",
        "abc123",
        "tog11721-k8",
    )
    .await;
    seed_funnel_event(
        &pool,
        "member_leave",
        "m1",
        "2026-09-21T18:00:00.000Z",
        "abc123",
        "tog11721-k9",
    )
    .await;

    type DailyRow = (String, i64, i64, i64, i64, i64);
    let daily: Vec<DailyRow> = sqlx::query_as(
        "SELECT day, joins, leaves, first_messages, first_voice_sessions, net_change
         FROM web_v1.funnel_daily ORDER BY day",
    )
    .fetch_all(&pool)
    .await
    .expect("funnel_daily");
    assert_eq!(
        daily,
        vec![
            (day_a.to_owned(), 3, 1, 1, 1, 2),
            (day_b.to_owned(), 1, 1, 0, 0, 0),
        ]
    );

    type SourceRow = (String, String, i64);
    let by_source: Vec<SourceRow> = sqlx::query_as(
        "SELECT day, source, joins FROM web_v1.funnel_by_source ORDER BY day, source",
    )
    .fetch_all(&pool)
    .await
    .expect("funnel_by_source");
    assert_eq!(
        by_source,
        vec![
            (day_a.to_owned(), "abc123".to_owned(), 2),
            (day_a.to_owned(), "unknown".to_owned(), 1),
            (day_b.to_owned(), "abc123".to_owned(), 1),
        ]
    );

    let members: Vec<(String, bool)> = sqlx::query_as(
        "SELECT member_id, is_current_member FROM web_v1.members ORDER BY member_id",
    )
    .fetch_all(&pool)
    .await
    .expect("members view");
    assert_eq!(
        members,
        vec![("m1".to_owned(), false), ("m2".to_owned(), false),]
    );

    fixture.close().await.expect("drop test database");
}

#[tokio::test]
async fn upcoming_and_next_serve_scheduled_and_active_only_as_utc() {
    let fixture = connect().await;
    let pool = fixture.pool().clone();
    let gate = JobGate::default();

    let instant = time::OffsetDateTime::now_utc() + time::Duration::hours(72);
    let wall = instant + time::Duration::hours(1);
    let offset_input = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}+01:00",
        wall.year(),
        u8::from(wall.month()),
        wall.day(),
        wall.hour(),
        wall.minute(),
        wall.second(),
        wall.nanosecond() / 1_000_000
    );
    let offset_utc = format_iso_utc(instant);

    let active_start = offset_iso_hours(-2);
    let sched_start = future_iso(2);
    let rows = normalize_events(&[
        raw_event("active-started", &active_start, 2),
        raw_event("sched-future", &sched_start, 1),
        raw_event("offset-zone", &offset_input, 1),
        raw_event("done", &future_iso(5), 3),
        raw_event("nix", &future_iso(5), 4),
        raw_event("far", &future_iso(100), 1),
        raw_event("stale-sched", &offset_iso_hours(-2), 1),
    ])
    .expect("mirror normalizes");
    {
        let _guard = gate.try_acquire().expect("acquire");
        replace_events(&pool, GUILD, OBSERVED_AT, &rows)
            .await
            .expect("swap mirror");
    }

    type UpcomingRow = (String, String, String, Option<String>, Option<String>);
    let upcoming: Vec<UpcomingRow> = sqlx::query_as(
        "SELECT event_id, name, starts_at, channel_id, description
         FROM web_v1.upcoming_events",
    )
    .fetch_all(&pool)
    .await
    .expect("upcoming view");
    assert_eq!(upcoming.len(), 3);
    assert_eq!(upcoming[0].0, "active-started");
    assert_eq!(upcoming[0].2, active_start);
    assert_eq!(upcoming[1].0, "sched-future");
    assert_eq!(upcoming[1].2, sched_start);
    assert_eq!(
        upcoming[2],
        (
            "offset-zone".to_owned(),
            "Event offset-zone".to_owned(),
            offset_utc,
            Some("voice-1".to_owned()),
            None,
        )
    );
    for row in &upcoming {
        assert!(
            row.2.ends_with('Z') && row.2.contains('T'),
            "non-UTC instant served: {}",
            row.2
        );
    }

    let next: Option<(String,)> = sqlx::query_as("SELECT event_id FROM web_v1.next_event")
        .fetch_optional(&pool)
        .await
        .expect("next view");
    assert_eq!(next.map(|(id,)| id), Some("active-started".to_owned()));

    {
        let _guard = gate.try_acquire().expect("acquire");
        replace_events(&pool, GUILD, OBSERVED_AT, &[])
            .await
            .expect("empty swap");
    }
    let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM web_v1.upcoming_events")
        .fetch_one(&pool)
        .await
        .expect("upcoming count");
    assert_eq!(count.0, 0);
    let next: Option<(String,)> = sqlx::query_as("SELECT event_id FROM web_v1.next_event")
        .fetch_optional(&pool)
        .await
        .expect("next empty");
    assert!(next.is_none());

    fixture.close().await.expect("drop test database");
}

#[tokio::test]
async fn job_gate_never_overlaps_ticks() {
    let gate = Arc::new(JobGate::default());
    let entered = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::new();
    for _ in 0..8 {
        let (gate, entered) = (Arc::clone(&gate), Arc::clone(&entered));
        handles.push(tokio::spawn(async move {
            let _guard = gate.try_acquire()?;
            entered.fetch_add(1, Ordering::SeqCst);
            tokio::task::yield_now().await;
            Some(())
        }));
    }
    let mut ran = 0;
    for h in handles {
        if h.await.expect("join").is_some() {
            ran += 1;
        }
    }
    assert_eq!(ran, 1, "exactly one tick holds the gate");
    assert_eq!(entered.load(Ordering::SeqCst), 1);
}

async fn recorded_contract_version(pool: &Pool<Postgres>) -> String {
    sqlx::query_scalar("SELECT contract_version FROM web_contract_meta")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn cutover_view_publication_is_atomic_guarded_and_idempotent() {
    let url = std::env::var("TWO_TEST_DATABASE_URL").unwrap();
    let fixture = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .unwrap();
    let pool = fixture.pool();
    sqlx::query("ALTER TABLE voice_spark_events RENAME TO displaced_contract_dependency")
        .execute(pool)
        .await
        .unwrap();
    let error = apply_web_contract(pool).await.unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("42P01")
    );
    let partial_schema: bool = sqlx::query_scalar("SELECT to_regnamespace('web_v1') IS NOT NULL")
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(!partial_schema);
    assert_eq!(recorded_contract_version(pool).await, "1.0");
    sqlx::query("ALTER TABLE displaced_contract_dependency RENAME TO voice_spark_events")
        .execute(pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../store/sql/web_v1.sql"))
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(recorded_contract_version(pool).await, "1.1");
    const VIEW_DEFINITIONS: &str =
        "SELECT viewname, definition FROM pg_views WHERE schemaname = 'web_v1' ORDER BY 1";
    let prior: Vec<(String, String)> = sqlx::query_as(VIEW_DEFINITIONS)
        .fetch_all(pool)
        .await
        .unwrap();
    assert_eq!(prior.len(), 11);
    for _ in 0..2 {
        apply_web_contract(pool).await.unwrap();
        assert_eq!(recorded_contract_version(pool).await, WEB_CONTRACT_VERSION);
        let installed: Vec<(String, String)> = sqlx::query_as(VIEW_DEFINITIONS)
            .fetch_all(pool)
            .await
            .unwrap();
        assert_eq!(installed.len(), WEB_CONTRACT_VIEWS.len());
        assert!(prior.iter().all(|view| installed.contains(view)));
    }
    sqlx::query("UPDATE web_contract_meta SET contract_version = '2.0'")
        .execute(pool)
        .await
        .unwrap();
    apply_web_contract(pool).await.unwrap();
    assert_eq!(recorded_contract_version(pool).await, "2.0");
    fixture.close().await.unwrap();
}
