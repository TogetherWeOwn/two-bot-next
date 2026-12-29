//! `/privacy opt-out` deletes stored per-server analytics and blocks later
//! analytics writes. Moderation, safety and delivery records stay unchanged.
//! Every test calls the real opt-out service on a migrated database.

use std::collections::BTreeMap;
use std::time::Duration;

use sqlx::PgPool;
use time::OffsetDateTime;
use two_bot_core::leveling::XpSource;
use two_bot_core::leveling_store::{apply_seasonal_decay, award, award_message, award_voice};
use two_bot_core::lobby_beacon::Timing;
use two_bot_core::lobby_beacon_store::{opted_out_starters, record_progress, reserve, Scope};
use two_bot_core::voice_seeding::SparkCandidate;
use two_bot_core::voice_seeding_store::{grant_founding_regular, Credit};
use two_bot_core::{format_iso_millis, now_iso, parse_iso_millis};
use two_bot_cutover::db::CutoverDb;
use two_bot_cutover::event_voice::{flush_event_voice_presence, record_event_voice_join};
use two_bot_cutover::mee6_xp::{apply_mee6_import, plan_mee6_import, Mee6ImportRow};
use two_bot_cutover::privacy::{opt_back_in, opt_out_member};
use two_bot_cutover::rollback_import::{apply_import, is_exportable_table, ImportRow};
use two_bot_testsupport::TestDatabase;

const GUILD: &str = "1545644954272137297";
const OTHER_GUILD: &str = "1545644954272137298";
const MEMBER: &str = "123456789012345678";
const OTHER: &str = "123456789012345679";
const PARTNER: &str = "123456789012345680";
const ACTOR: &str = "member:self-serve";
const VOICE_CHANNEL: &str = "1545644954272137400";

/// Tables an opt-out empties for the member. Listed here rather than read
/// from the service, so dropping one from the service fails this suite.
const ANALYTICS: [&str; 19] = [
    "community_facts",
    "event_store",
    "event_voice_presence",
    "event_voice_sessions",
    "events",
    "invite_snapshots",
    "lobby_beacons",
    "member_badges",
    "member_catchup_members",
    "member_levels",
    "member_season_xp",
    "member_voice_seeding_stats",
    "members",
    "steam_member_games",
    "steam_member_links",
    "voice_seeding_daily",
    "voice_spark_events",
    "xp_awards",
    "xp_cooldowns",
];

/// Tables the member's own activity can write after an opt-out.
const WRITTEN: [&str; 10] = [
    "event_voice_presence",
    "lobby_beacons",
    "member_badges",
    "member_levels",
    "member_season_xp",
    "member_voice_seeding_stats",
    "voice_seeding_daily",
    "voice_spark_events",
    "xp_awards",
    "xp_cooldowns",
];

async fn database() -> Option<(TestDatabase, CutoverDb)> {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert_ne!(
            std::env::var("GITHUB_ACTIONS").as_deref(),
            Ok("true"),
            "CI must configure the opt-out analytics database suite"
        );
        eprintln!("SKIP opt-out analytics integration: TWO_TEST_DATABASE_URL not set");
        return None;
    };
    let fixture = TestDatabase::create(&url, &sqlx::migrate!("./migrations"))
        .await
        .expect("disposable migrated database");
    let db = CutoverDb::from_pool(fixture.pool().clone());
    Some((fixture, db))
}

type Rows = BTreeMap<String, Vec<String>>;

async fn table_rows(pool: &PgPool, table: &str) -> Vec<String> {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT to_jsonb(t)::text FROM {table} t ORDER BY to_jsonb(t)::text"
    )))
    .fetch_all(pool)
    .await
    .expect("table rows")
}

/// Every row of every table in the migrated schema.
async fn all_rows(pool: &PgPool) -> Rows {
    let tables: Vec<String> =
        sqlx::query_scalar("SELECT tablename::text FROM pg_tables WHERE schemaname = 'public'")
            .fetch_all(pool)
            .await
            .expect("tables");
    let mut rows = Rows::new();
    for table in tables {
        let current = table_rows(pool, &table).await;
        rows.insert(table, current);
    }
    rows
}

fn names_member(row: &str) -> bool {
    row.contains(GUILD) && row.contains(MEMBER)
}

async fn seed(pool: &PgPool) {
    sqlx::raw_sql(include_str!("fixtures/member_erasure.sql"))
        .execute(pool)
        .await
        .expect("fixture for every erasable table");
    // The shared fixture only makes the member a starter. Add the joiner
    // role, a key-only match and a pair the member has no part in.
    sqlx::query(
        "INSERT INTO voice_spark_events
           (guild_id, season_id, channel_id, starter_id, joiner_id, pair_low_id, pair_high_id,
            idempotency_key, solo_wait_seconds, overlap_seconds, starter_xp, joiner_xp, occurred_at)
         VALUES ($1, '2026-Q4', '101', $3, $2, $2, $3, 'joined', 120, 300, 75, 50, now()),
                ($1, '2026-Q4', '101', $3, $4, $3, $4, 'imported:' || $2 || ':1', 120, 300, 75, 50, now()),
                ($1, '2026-Q4', '101', $3, $4, $3, $4, 'unrelated', 120, 300, 75, 50, now())",
    )
    .bind(GUILD)
    .bind(MEMBER)
    .bind(OTHER)
    .bind(PARTNER)
    .execute(pool)
    .await
    .expect("spark fixtures");
    // Rows of every age, for the member and for someone else.
    sqlx::query(
        "INSERT INTO xp_awards (guild_id, member_id, source, xp, occurred_at)
         SELECT $1, member, 'message', 15, now() - make_interval(days => age)
         FROM unnest(ARRAY[$2, $3]) AS member, unnest(ARRAY[0, 31, 400, 1200]) AS age",
    )
    .bind(GUILD)
    .bind(MEMBER)
    .bind(OTHER)
    .execute(pool)
    .await
    .expect("award fixtures");
}

#[tokio::test]
async fn opt_out_deletes_all_member_analytics_and_no_other_row() {
    let Some((fixture, db)) = database().await else {
        return;
    };
    let pool = fixture.pool();
    seed(pool).await;
    let before = all_rows(pool).await;
    for table in ANALYTICS {
        assert!(
            before[table].iter().any(|row| names_member(row)),
            "the fixture must store the member in {table}"
        );
    }

    let counts = opt_out_member(&db, GUILD, MEMBER, ACTOR)
        .await
        .expect("opt-out commits");
    let after = all_rows(pool).await;

    let mut kept = Vec::new();
    for (table, rows) in &before {
        if matches!(table.as_str(), "privacy_opt_outs" | "privacy_opt_out_audit") {
            assert_eq!(after[table].len(), 1, "{table}");
            continue;
        }
        if table.as_str() == "leaderboard_hide_revision" {
            assert_eq!(rows.len(), 1, "{table} before");
            assert_eq!(after[table].len(), 1, "{table} after");
            let before_val: serde_json::Value =
                serde_json::from_str(&rows[0]).expect("before revision json");
            let after_val: serde_json::Value =
                serde_json::from_str(&after[table][0]).expect("after revision json");
            assert_eq!(before_val["singleton"], true, "{table} before singleton");
            assert_eq!(after_val["singleton"], true, "{table} after singleton");
            assert_eq!(
                after_val["revision"].as_i64(),
                Some(before_val["revision"].as_i64().unwrap() + 1),
                "{table} must advance by exactly 1 on privacy opt-out"
            );
            continue;
        }
        let mut expected = rows.clone();
        if ANALYTICS.contains(&table.as_str()) {
            expected.retain(|row| !names_member(row));
            if after[table].iter().any(|row| names_member(row)) {
                kept.push(table.as_str());
                continue;
            }
            let purged = counts.iter().find(|count| count.table == *table);
            assert_eq!(
                purged.map(|count| count.rows),
                Some((rows.len() - expected.len()) as i64),
                "{table}"
            );
        }
        assert_eq!(after[table], expected, "{table} changed for someone else");
    }
    assert!(
        kept.is_empty(),
        "opt-out kept the member's rows in {kept:?}"
    );
    fixture.close().await.expect("drop database");
}

/// What a file has if these tables are exported as they are.
async fn export(pool: &PgPool, tables: &[&str]) -> Vec<ImportRow> {
    let mut rows = Vec::new();
    for table in tables {
        for row in table_rows(pool, table).await {
            rows.push(ImportRow {
                table: (*table).to_owned(),
                row: serde_json::from_str(&row).expect("row"),
            });
        }
    }
    rows
}

/// The file is from before the opt-out, and the target has only that. The import adds what
/// the opt-out itself would keep, whoever is named how, and counts the rest apart.
#[tokio::test]
async fn a_rollback_import_adds_only_what_the_opt_out_would_keep() {
    let Some((source, db)) = database().await else {
        return;
    };
    let pool = source.pool();
    seed(pool).await;
    sqlx::raw_sql(
        "INSERT INTO guild_analytics_settings (guild_id) VALUES ('1545644954272137297');
         INSERT INTO event_instance_windows
           (guild_id, event_id, instance_starts_at, starts_at, status, observed_at)
           VALUES ('1545644954272137297', 'window-only', now(), now(), 'scheduled', '2026-10-01T00:00:00.000Z');
         INSERT INTO event_voice_presence (event_id, instance, user_id, joined_at)
           VALUES ('window-only', now(), '123456789012345678', now());
         INSERT INTO event_store (guild_id, event_type, actor_id, event_time, dedup_key)
           VALUES ('1545644954272137297', 'GUILD_AUDIT_LOG_ENTRY_CREATE', '123456789012345678', now(), 'live-audit');
         INSERT INTO events (guild_id, event_type, occurred_at, source, metadata, idempotency_key)
           VALUES ('1545644954272137297', 'member_join', now(), 'fixture', 'id=123456789012345678', 'metadata'),
                  ('1545644954272137297', 'member_join', now(), 'fixture', 'id=1234567890123456780', 'longer');
         INSERT INTO lobby_beacons
           (id, guild_id, voice_channel_id, text_channel_id, message_id, starter_id, status)
           VALUES ('open', '1545644954272137297', '103', '102', 'open', '123456789012345678', 'open');",
    )
    .execute(pool)
    .await
    .expect("more rows about the member");
    let mut tables = ANALYTICS.to_vec();
    tables.retain(|table| is_exportable_table(table));
    assert_eq!(tables.len(), 17, "the Steam tables are never exported");
    tables.extend([
        "scheduled_events",
        "event_instance_windows",
        "tickets",
        "moderation_audit",
        "automod_violations",
        "guild_analytics_settings",
    ]);
    let file = export(pool, &tables).await;
    let purged = opt_out_member(&db, GUILD, MEMBER, ACTOR)
        .await
        .expect("opt-out in the source");
    let (target, target_db) = database().await.expect("second database");
    opt_out_member(&target_db, GUILD, MEMBER, ACTOR)
        .await
        .expect("opt-out in the target");

    for (run, back_in) in [("first", false), ("second", false), ("back in", true)] {
        if back_in {
            assert!(opt_back_in(&target_db, GUILD, MEMBER).await.unwrap());
        }
        let outcome = apply_import(target.pool(), &file).await.expect("import");
        assert_eq!(outcome.total(), file.len() as u64, "{run}");
        // The file does not show the opt-out, so the import names it while it lasts.
        let keys = &outcome.divergent_keys;
        assert_eq!(outcome.divergent, u64::from(!back_in), "{run}: {keys:?}");
        assert_eq!(outcome.per_table.len(), tables.len(), "{run}");
        for result in &outcome.per_table {
            let table = result.table.as_str();
            let kept = table_rows(pool, table).await;
            assert_eq!(
                table_rows(target.pool(), table).await,
                kept,
                "{run}: {table}"
            );
            let left_out = purged
                .iter()
                .find(|count| count.table == table)
                .map_or(0, |count| count.rows as u64);
            let kept = kept.len() as u64;
            let new = if run == "first" { kept } else { 0 };
            assert_eq!(
                (
                    result.inserted,
                    result.skipped,
                    result.left_out,
                    result.divergent
                ),
                (new, kept - new, left_out, 0),
                "{run}: {table}"
            );
        }
        let left_out: i64 = purged.iter().map(|count| count.rows).sum();
        let steam = 2;
        assert_eq!(outcome.left_out as i64, left_out - steam, "{run}");
        // The open card is there only because the bot has to close it in Discord.
        let to_close = opted_out_starters(target.pool(), GUILD.parse().unwrap()).await;
        assert_eq!(to_close.unwrap(), [MEMBER.parse::<u64>().unwrap()], "{run}");
    }
    source.close().await.expect("drop database");
    target.close().await.expect("drop database");
}

/// An import of an earlier version left the opt-out without its receipt on the live
/// database. The target still has everything of the member.
#[tokio::test]
async fn an_imported_opt_out_without_a_receipt_deletes_what_the_target_has() {
    let Some((fixture, db)) = database().await else {
        return;
    };
    let pool = fixture.pool();
    seed(pool).await;
    let before = all_rows(pool).await;
    let at: serde_json::Value = sqlx::query_scalar("SELECT to_jsonb(clock_timestamp())")
        .fetch_one(pool)
        .await
        .unwrap();
    let row = serde_json::json!({"guild_id": GUILD, "member_id": MEMBER, "opted_out_at": at});
    let table = "privacy_opt_outs".to_owned();
    let file = [ImportRow { table, row }];
    for run in 1..=2 {
        let outcome = apply_import(pool, &file).await.expect("import");
        assert_eq!(outcome.erased > 0, run == 1, "{run}");
        assert_eq!((outcome.left_out, outcome.divergent), (0, 0), "{run}");
        let after = all_rows(pool).await;
        for (table, rows) in &before {
            if matches!(table.as_str(), "privacy_opt_outs" | "privacy_opt_out_audit") {
                assert_eq!(after[table].len(), 1, "{run}: {table}");
                continue;
            }
            let mut expected = rows.clone();
            if ANALYTICS.contains(&table.as_str()) {
                expected.retain(|row| !names_member(row));
            }
            assert_eq!(after[table], expected, "{run}: {table}");
        }
    }
    assert!(opt_back_in(&db, GUILD, MEMBER).await.unwrap());
    let outcome = apply_import(pool, &file).await.expect("import");
    assert_eq!((outcome.left_out, outcome.divergent), (1, 0));
    assert!(table_rows(pool, "privacy_opt_outs").await.is_empty());
    fixture.close().await.expect("drop database");
}

/// Several members ask at the same moment, and each needs the tables that the others use.
#[tokio::test]
async fn members_who_opt_out_at_the_same_moment_all_succeed() {
    let Some((fixture, db)) = database().await else {
        return;
    };
    let pool = fixture.pool();
    let mut gate = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE community_facts IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *gate)
        .await
        .unwrap();
    let asked = [MEMBER, OTHER, PARTNER].map(|member| {
        let db = db.clone();
        tokio::spawn(async move { opt_out_member(&db, GUILD, member, ACTOR).await })
    });
    let all_wait = async {
        while !sqlx::query_scalar::<_, bool>(
            "SELECT count(DISTINCT pid) = 3 FROM pg_locks WHERE locktype = 'relation' AND NOT granted
             AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
        )
        .fetch_one(pool)
        .await
        .unwrap()
        {
            tokio::time::sleep(Duration::from_millis(3)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(3), all_wait)
        .await
        .expect("three opt-outs wait for the table");
    gate.commit().await.unwrap();
    let mut failed = Vec::new();
    for opt_out in asked {
        if let Err(error) = opt_out.await.unwrap() {
            failed.push(error);
        }
    }
    assert!(failed.is_empty(), "{failed:?}");
    assert_eq!(table_rows(pool, "privacy_opt_outs").await.len(), 3);
    fixture.close().await.expect("drop database");
}

/// Send one of each analytics write for the pair. Times end at `at_ms`.
async fn write_activity(pool: &PgPool, member: &str, partner: &str, at_ms: i64) {
    let at = format_iso_millis(at_ms);
    let guild: u64 = GUILD.parse().unwrap();
    let (id, partner): (u64, u64) = (member.parse().unwrap(), partner.parse().unwrap());
    award_message(pool, GUILD, member, &at, Some("101"), None, false)
        .await
        .expect("message award");
    award_voice(pool, GUILD, member, 60, &at, Some("101"))
        .await
        .expect("voice award");
    award(pool, GUILD, member, XpSource::Voice, 5, &at, None)
        .await
        .expect("raw award");
    let end = at_ms as u64;
    Credit::Solo(101, (id, end - 900_000..end))
        .persist(pool, guild)
        .await
        .expect("solo credit");
    for (starter_id, joiner_id) in [(id, partner), (partner, id)] {
        let spark = SparkCandidate {
            starter_id,
            joiner_id,
            solo_eligible_since_ms: end - 420_000,
            overlap_since_ms: end - 300_000,
        };
        Credit::Spark(101, spark)
            .persist(pool, guild)
            .await
            .expect("spark credit");
    }
}

/// The writes that carry no activity time of their own.
async fn write_untimed(db: &CutoverDb, member: &str, beacon: u64) {
    let pool = db.pool();
    let guild: u64 = GUILD.parse().unwrap();
    let id: u64 = member.parse().unwrap();
    grant_founding_regular(pool, guild, id, "fixture")
        .await
        .expect("badge");
    let scope = Scope {
        guild,
        text_channel: 2,
        role: 3,
        timing: Timing::default(),
    };
    reserve(pool, &scope, beacon, beacon, id)
        .await
        .expect("beacon reservation");
    record_event_voice_join(pool, VOICE_CHANNEL, member)
        .await
        .expect("event voice join");
    let instance: OffsetDateTime =
        sqlx::query_scalar("SELECT instance_starts_at FROM event_voice_channels")
            .fetch_one(pool)
            .await
            .expect("binding");
    flush_event_voice_presence(pool, "ev-opt-out", instance, &[member.to_owned()])
        .await
        .expect("event voice repair");
    let row = Mee6ImportRow {
        member_id: member.to_owned(),
        xp: 100,
        level: None,
    };
    let plan = plan_mee6_import(db, GUILD, &[row], true)
        .await
        .expect("import plan");
    assert!(plan.accounting.balances, "{:?}", plan.accounting);
    apply_mee6_import(db, GUILD, &plan.apply, &now_iso())
        .await
        .expect("import");
}

async fn prepare_writers(pool: &PgPool) {
    sqlx::raw_sql(
        "CREATE TABLE lobby_beacon_settings (
           guild_id text PRIMARY KEY, beacon_channel_id text NOT NULL,
           opt_in_role_id text NOT NULL, auto_beacon_enabled boolean NOT NULL,
           excluded_channel_ids text[] NOT NULL, solo_dwell_seconds integer NOT NULL,
           ping_cooldown_seconds integer NOT NULL);
         INSERT INTO lobby_beacon_settings
           VALUES ('1545644954272137297', '2', '3', true, '{}', 75, 1800);
         INSERT INTO scheduled_events
           (guild_id, event_id, name, starts_at, channel_id, description, status, updated_at)
           VALUES ('1545644954272137297', 'ev-opt-out', 'fixture', '2026-11-01T20:00:00Z',
                   NULL, NULL, 'scheduled', '2026-10-01T00:00:00Z');
         INSERT INTO event_voice_channels
           (event_id, instance_starts_at, starts_at, voice_channel_id, status, updated_at)
           VALUES ('ev-opt-out', '2026-11-01T20:00:00Z', '2026-11-01T20:00:00Z',
                   '1545644954272137400', 'creating', now());",
    )
    .execute(pool)
    .await
    .expect("writer prerequisites");
}

async fn written_tables(pool: &PgPool, member: &str) -> Vec<&'static str> {
    let mut written = Vec::new();
    for table in WRITTEN {
        if table_rows(pool, table)
            .await
            .iter()
            .any(|row| row.contains(member))
        {
            written.push(table);
        }
    }
    written
}

#[tokio::test]
async fn opt_out_blocks_every_later_analytics_write_for_that_member_only() {
    let Some((fixture, db)) = database().await else {
        return;
    };
    let pool = fixture.pool();
    prepare_writers(pool).await;
    opt_out_member(&db, GUILD, MEMBER, ACTOR)
        .await
        .expect("opt-out commits");

    let now = parse_iso_millis(&now_iso()).unwrap();
    write_activity(pool, MEMBER, PARTNER, now).await;
    write_untimed(&db, MEMBER, 4).await;
    assert_eq!(
        written_tables(pool, MEMBER).await,
        Vec::<&str>::new(),
        "an opted-out member's activity was stored"
    );

    write_activity(pool, OTHER, PARTNER, now).await;
    write_untimed(&db, OTHER, 5).await;
    assert_eq!(
        written_tables(pool, OTHER).await,
        WRITTEN,
        "another member's activity must still be stored"
    );
    let summary = apply_mee6_import(
        &db,
        GUILD,
        &[Mee6ImportRow {
            member_id: MEMBER.to_owned(),
            xp: 100,
            level: None,
        }],
        &now_iso(),
    )
    .await
    .expect("an opt-out after planning is skipped at the write");
    assert_eq!(summary.inserted, 0);
    assert_eq!(written_tables(pool, MEMBER).await, Vec::<&str>::new());
    fixture.close().await.expect("drop database");
}

#[tokio::test]
async fn activity_from_before_the_opt_out_stays_out_after_opting_back_in() {
    let Some((fixture, db)) = database().await else {
        return;
    };
    let pool = fixture.pool();
    let queued = parse_iso_millis(&now_iso()).unwrap();
    opt_out_member(&db, GUILD, MEMBER, ACTOR)
        .await
        .expect("opt-out commits");
    assert!(opt_back_in(&db, GUILD, MEMBER).await.expect("opt-in"));

    write_activity(pool, MEMBER, PARTNER, queued).await;
    // This session ended after the opt-out but started before it.
    let ended = format_iso_millis(parse_iso_millis(&now_iso()).unwrap() + 1);
    award_voice(pool, GUILD, MEMBER, 3600, &ended, None)
        .await
        .expect("voice award");
    // The duration was rounded down from 60.999 s, so this session also began
    // before the opt-out.
    let opted_out: i64 = sqlx::query_scalar(
        "SELECT ceil(EXTRACT(EPOCH FROM opted_out_at) * 1000)::bigint FROM privacy_opt_out_audit",
    )
    .fetch_one(pool)
    .await
    .expect("receipt");
    award_voice(
        pool,
        GUILD,
        MEMBER,
        60,
        &format_iso_millis(opted_out + 60_900),
        None,
    )
    .await
    .expect("voice award");
    assert_eq!(written_tables(pool, MEMBER).await, Vec::<&str>::new());

    tokio::time::sleep(Duration::from_millis(5)).await;
    award_message(pool, GUILD, MEMBER, &now_iso(), None, None, false)
        .await
        .expect("message award");
    assert_eq!(
        written_tables(pool, MEMBER).await,
        [
            "member_levels",
            "member_season_xp",
            "xp_awards",
            "xp_cooldowns"
        ],
        "new activity is stored again"
    );
    fixture.close().await.expect("drop database");
}

async fn wait_for_pair_lock_waiters(pool: &PgPool, expected: i64) {
    for _ in 0..500 {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND NOT granted
             AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
        )
        .fetch_one(pool)
        .await
        .expect("lock waiters");
        if waiting == expected {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no {expected} waiters on the member's privacy lock");
}

/// Hold the pair lock, queue the opt-out and an award in each order, release.
#[tokio::test]
async fn an_award_racing_the_opt_out_leaves_nothing_in_either_order() {
    for opt_out_first in [true, false] {
        let Some((fixture, db)) = database().await else {
            return;
        };
        let pool = fixture.pool().clone();
        let mut gate = pool.begin().await.expect("gate");
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("privacy:{GUILD}:{MEMBER}"))
            .execute(&mut *gate)
            .await
            .expect("hold the pair lock");
        let opt_out = {
            let db = db.clone();
            async move { opt_out_member(&db, GUILD, MEMBER, ACTOR).await.map(|_| ()) }
        };
        let give = {
            let pool = pool.clone();
            async move {
                award_message(&pool, GUILD, MEMBER, &now_iso(), None, None, false)
                    .await
                    .map(|_| ())
            }
        };
        let (first, second);
        if opt_out_first {
            let task = tokio::spawn(opt_out);
            wait_for_pair_lock_waiters(&pool, 1).await;
            let other = tokio::spawn(give);
            wait_for_pair_lock_waiters(&pool, 2).await;
            gate.commit().await.expect("release");
            first = task.await.unwrap().map_err(|error| error.to_string());
            second = other.await.unwrap().map_err(|error| error.to_string());
        } else {
            let task = tokio::spawn(give);
            wait_for_pair_lock_waiters(&pool, 1).await;
            let other = tokio::spawn(opt_out);
            wait_for_pair_lock_waiters(&pool, 2).await;
            gate.commit().await.expect("release");
            first = task.await.unwrap().map_err(|error| error.to_string());
            second = other.await.unwrap().map_err(|error| error.to_string());
        }
        assert_eq!((first, second), (Ok(()), Ok(())));
        assert_eq!(
            written_tables(&pool, MEMBER).await,
            Vec::<&str>::new(),
            "opt-out first: {opt_out_first}"
        );
        fixture.close().await.expect("drop database");
    }
}

#[tokio::test]
async fn a_failed_receipt_restores_every_deleted_row() {
    let Some((fixture, db)) = database().await else {
        return;
    };
    let pool = fixture.pool();
    seed(pool).await;
    sqlx::raw_sql(
        "CREATE FUNCTION refuse_receipt() RETURNS trigger LANGUAGE plpgsql AS
           $$ BEGIN RAISE EXCEPTION 'fixture refuses the receipt'; END $$;
         CREATE TRIGGER refuse_receipt BEFORE INSERT ON privacy_opt_out_audit
           FOR EACH ROW EXECUTE FUNCTION refuse_receipt();",
    )
    .execute(pool)
    .await
    .expect("receipt fault");
    let before = all_rows(pool).await;
    assert!(opt_out_member(&db, GUILD, MEMBER, ACTOR).await.is_err());
    assert_eq!(all_rows(pool).await, before);
    fixture.close().await.expect("drop database");
}

/// Rows stored before this rule existed stay as they are: decay must not add
/// a new award for an opted-out member.
#[tokio::test]
async fn seasonal_decay_skips_an_opted_out_member() {
    let Some((fixture, _db)) = database().await else {
        return;
    };
    let pool = fixture.pool();
    sqlx::query(
        "INSERT INTO member_season_xp (guild_id, season_id, member_id, seasonal_xp, updated_at)
         SELECT $1, '2026-Q4', member, 1000, now() - interval '60 days'
         FROM unnest(ARRAY[$2, $3]) AS member",
    )
    .bind(GUILD)
    .bind(MEMBER)
    .bind(OTHER)
    .execute(pool)
    .await
    .expect("season rows");
    sqlx::query("INSERT INTO privacy_opt_outs (guild_id, member_id) VALUES ($1, $2), ($3, $4)")
        .bind(GUILD)
        .bind(MEMBER)
        .bind(OTHER_GUILD)
        .bind(OTHER)
        .execute(pool)
        .await
        .expect("suppression");
    let decayed = apply_seasonal_decay(pool, GUILD, "2026-Q4", &now_iso())
        .await
        .expect("decay");
    assert_eq!(decayed, 1);
    let awards: Vec<String> = sqlx::query_scalar("SELECT member_id FROM xp_awards")
        .fetch_all(pool)
        .await
        .expect("awards");
    assert_eq!(awards, [OTHER]);
    fixture.close().await.expect("drop database");
}

/// An open card is still on Discord, so its row stays until the card closes.
#[tokio::test]
async fn an_open_lobby_card_is_deleted_when_it_closes() {
    let Some((fixture, db)) = database().await else {
        return;
    };
    let pool = fixture.pool();
    let guild: u64 = GUILD.parse().unwrap();
    sqlx::query(
        "INSERT INTO lobby_beacons
           (id, guild_id, voice_channel_id, text_channel_id, message_id, starter_id, status, closed_at)
         VALUES ('7', $1, '11', '2', '70', $2, 'open', NULL),
                ('8', $1, '12', '2', '80', $2, 'closed', now()),
                ('9', $1, '13', '2', '90', $3, 'open', NULL)",
    )
    .bind(GUILD)
    .bind(MEMBER)
    .bind(OTHER)
    .execute(pool)
    .await
    .expect("cards");
    opt_out_member(&db, GUILD, MEMBER, ACTOR)
        .await
        .expect("opt-out commits");
    let ids = "SELECT id FROM lobby_beacons ORDER BY id";
    let open: Vec<String> = sqlx::query_scalar(ids).fetch_all(pool).await.unwrap();
    assert_eq!(open, ["7", "9"]);

    for id in [7, 9] {
        record_progress(pool, guild, id, 1, false, false)
            .await
            .expect("card update");
    }
    let open: Vec<String> = sqlx::query_scalar(ids).fetch_all(pool).await.unwrap();
    assert_eq!(open, ["7", "9"]);
    for id in [7, 9] {
        record_progress(pool, guild, id, 1, false, true)
            .await
            .expect("card close");
    }
    let closed: Vec<String> = sqlx::query_scalar(ids).fetch_all(pool).await.unwrap();
    assert_eq!(closed, ["9"]);
    fixture.close().await.expect("drop database");
}
