//! Service-level cover for `two_bot_cutover::privacy`: the atomic
//! purge-plus-suppression-plus-receipt, opt-back-in, and the analytics
//! toggle round trip. The acceptance contract itself lives in
//! `privacy_opt_out.rs`, which this file never duplicates: these tests call
//! the service instead of simulating it with raw SQL.

#[path = "fixtures/steam_databases.rs"]
mod steam_fixture;

use sqlx::Row;
use steam_fixture::{SteamDatabases, ERASED, SURVIVOR};
use two_bot_core::database_tls::TlsPolicy;
use two_bot_cutover::db::{record_event, CutoverDb, FunnelWrite};
use two_bot_cutover::member_erasure::{erase_member, ErasureMode};
use two_bot_cutover::privacy::steam_import::{refresh, RefreshError};
use two_bot_cutover::privacy::{
    analytics_settings, opt_back_in, opt_out_member, set_analytics_settings,
};
use two_bot_testsupport::TestDatabase;

const GUILD: &str = "1545644954272137297";
const OTHER_GUILD: &str = "1545644954272137298";
const MEMBER: &str = "123456789012345678";
const OTHER_MEMBER: &str = "123456789012345679";

async fn database() -> Option<(TestDatabase, CutoverDb)> {
    let base_url = match std::env::var("TWO_TEST_DATABASE_URL") {
        Ok(url) => url,
        Err(_) => {
            assert_ne!(
                std::env::var("GITHUB_ACTIONS").as_deref(),
                Ok("true"),
                "CI must configure the privacy service database suite"
            );
            eprintln!("SKIP privacy service integration: TWO_TEST_DATABASE_URL not set");
            return None;
        }
    };
    let test_db = TestDatabase::create(&base_url, &sqlx::migrate!("./migrations"))
        .await
        .expect("disposable migrated database");
    let fixture_url = match base_url.rsplit_once('/') {
        Some((head, _)) => format!("{head}/{}", test_db.name()),
        None => base_url,
    };
    let db = two_bot_cutover::connect_with_tls(&fixture_url, 5, true, TlsPolicy::LocalOnly)
        .await
        .expect("connect to owned disposable database");
    Some((test_db, db))
}

fn event(guild: &str, member: &str, event_type: &str) -> FunnelWrite {
    FunnelWrite {
        member_id: Some(member.to_owned()),
        guild_id: guild.to_owned(),
        event_type: event_type.to_owned(),
        occurred_at: "2026-10-12T00:00:00Z".to_owned(),
        source: "privacy-service-fixture".to_owned(),
        metadata: Some("{}".to_owned()),
    }
}

/// The service purges, suppresses and receipts in one call; later writes
/// drop, other pairs are untouched, and opt-back-in restores persistence.
#[tokio::test]
async fn service_opt_out_purges_suppresses_audits_then_reenables() {
    let Some((test_db, db)) = database().await else {
        return;
    };

    for (guild, member) in [
        (GUILD, MEMBER),
        (GUILD, OTHER_MEMBER),
        (OTHER_GUILD, MEMBER),
    ] {
        record_event(&db, &event(guild, member, "first_message"))
            .await
            .unwrap();
    }

    let counts = opt_out_member(&db, GUILD, MEMBER, "operator:privacy-review")
        .await
        .expect("service opt-out commits");
    assert_eq!(counts.len(), 7);
    let purged: i64 = counts.iter().map(|c| c.rows).sum();
    assert_eq!(purged, 2, "one events row plus one members row");

    let (inserted, _) = record_event(&db, &event(GUILD, MEMBER, "first_message"))
        .await
        .unwrap();
    assert!(
        !inserted,
        "suppressed pair stays dropped after the service call"
    );
    // `member_join` is repeatable per timestamp, so a fresh join proves the
    // other member still persists while the opted-out pair drops.
    let mut join = event(GUILD, OTHER_MEMBER, "member_join");
    join.occurred_at = "2026-10-12T01:00:00Z".to_owned();
    let (inserted, _) = record_event(&db, &join).await.unwrap();
    assert!(inserted, "other members keep persisting after the opt-out");
    let receipts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM privacy_opt_out_audit WHERE guild_id = $1 AND member_id = $2",
    )
    .bind(GUILD)
    .bind(MEMBER)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(receipts, 1);

    assert!(opt_back_in(&db, GUILD, MEMBER).await.unwrap());
    assert!(!opt_back_in(&db, GUILD, MEMBER).await.unwrap());
    let (inserted, _) = record_event(&db, &event(GUILD, MEMBER, "second_message"))
        .await
        .unwrap();
    assert!(inserted, "opt-back-in restores persistence");

    db.close().await;
    test_db.close().await.unwrap();
}

// Each identity can identify the opted-out member independently. Exercise
// rows with several subjects, the same user in another guild, and the audit
// exception through both purge and writes hitting the database trigger.
const SNAPSHOT_KINDS: &str = include_str!("fixtures/snapshot_erasure_kinds.txt");
const CAPTURE_FIXTURE: &str = "
    INSERT INTO event_store
        (dedup_key, event_type, guild_id, user_id, actor_id, target_id, inviter_id, event_time)
    SELECT prefix || '-' || suffix, kind, guild, subject, actor, target, inviter, now()
    FROM (VALUES
        ('user', 'MESSAGE_CREATE', $1::text, $3::text, NULL, NULL, NULL),
        ('actor', 'THREAD_MEMBER_UPDATE', $1, $4, $3, NULL, NULL),
        ('target', 'INTERACTION_CREATE', $1, $4, NULL, $3, NULL),
        ('inviter', 'INVITE_CREATE', $1, NULL, NULL, NULL, $3),
        ('other-guild', 'GUILD_MEMBER_ADD', $2::text, $3, NULL, NULL, NULL),
        ('other-user', 'MESSAGE_REACTION_ADD', $1, $4::text, NULL, NULL, NULL),
        ('anonymous', 'VOICE_SERVER_UPDATE', $1, NULL, NULL, NULL, NULL),
        ('audit', 'GUILD_AUDIT_LOG_ENTRY_CREATE', $1, NULL, $3, $4, NULL)
        UNION ALL SELECT kind, kind, $1, $3, NULL, NULL, NULL
        FROM regexp_split_to_table(btrim($6::text), '[[:space:]]+') kinds(kind)
        WHERE kind <> ''
    ) AS fixture(suffix, kind, guild, subject, actor, target, inviter)
    CROSS JOIN (SELECT $5::text AS prefix) AS key
    ON CONFLICT (dedup_key) DO NOTHING";

async fn insert_capture_fixture(pool: &sqlx::PgPool, prefix: &str) -> u64 {
    sqlx::query(CAPTURE_FIXTURE)
        .bind(GUILD)
        .bind(OTHER_GUILD)
        .bind(MEMBER)
        .bind(OTHER_MEMBER)
        .bind(prefix)
        .bind(SNAPSHOT_KINDS)
        .execute(pool)
        .await
        .unwrap()
        .rows_affected()
}

#[tokio::test]
async fn event_store_opt_out_purges_and_suppresses_only_scoped_analytics() {
    let Some((test_db, db)) = database().await else {
        return;
    };

    sqlx::raw_sql(include_str!(
        "../migration-candidates/event_store_member_index.sql"
    ))
    .execute(db.pool())
    .await
    .expect("build the capture activation index in the disposable database");
    let snapshot_kinds = SNAPSHOT_KINDS.lines().count() as u64;
    assert_eq!(
        insert_capture_fixture(db.pool(), "seed").await,
        8 + snapshot_kinds
    );
    let counts = opt_out_member(&db, GUILD, MEMBER, "member:self-serve")
        .await
        .unwrap();
    assert_eq!(
        counts
            .iter()
            .find(|count| count.table == "event_store")
            .unwrap()
            .rows,
        4 + snapshot_kinds as i64
    );
    let survivors: Vec<String> =
        sqlx::query_scalar("SELECT dedup_key FROM event_store ORDER BY dedup_key")
            .fetch_all(db.pool())
            .await
            .unwrap();
    assert_eq!(
        survivors,
        [
            "seed-anonymous",
            "seed-audit",
            "seed-other-guild",
            "seed-other-user"
        ]
    );
    assert_eq!(insert_capture_fixture(db.pool(), "replay").await, 4);

    let mut stale_snapshot = db.pool().begin().await.unwrap();
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        .execute(&mut *stale_snapshot)
        .await
        .unwrap();
    let error = sqlx::query(
        "INSERT INTO event_store (event_type, guild_id, user_id, event_time, dedup_key)
         VALUES ('MESSAGE_CREATE', $1, $2, now(), 'stale')",
    )
    .bind(GUILD)
    .bind(MEMBER)
    .execute(&mut *stale_snapshot)
    .await
    .unwrap_err();
    assert_eq!(
        error
            .as_database_error()
            .and_then(|db| db.code())
            .as_deref(),
        Some("0A000")
    );
    stale_snapshot.rollback().await.unwrap();

    assert!(opt_back_in(&db, GUILD, MEMBER).await.unwrap());
    assert_eq!(
        insert_capture_fixture(db.pool(), "opted-in").await,
        8 + snapshot_kinds
    );
    let mode = ErasureMode::Execute {
        actor: "member:self-serve",
    };
    let erased = erase_member(db.pool(), GUILD, MEMBER, mode).await.unwrap();
    let captured = erased
        .iter()
        .find(|count| count.table == "event_store")
        .unwrap();
    assert_eq!(captured.rows, 7 + snapshot_kinds as i64);
    db.close().await;
    test_db.close().await.unwrap();
}

#[tokio::test]
async fn event_store_writer_waiting_on_opt_out_observes_committed_suppression() {
    let Some((test_db, db)) = database().await else {
        return;
    };

    let mut opt_out = db.pool().begin().await.unwrap();
    sqlx::query("LOCK TABLE event_store IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *opt_out)
        .await
        .unwrap();
    sqlx::query("INSERT INTO privacy_opt_outs (guild_id, member_id) VALUES ($1, $2)")
        .bind(GUILD)
        .bind(MEMBER)
        .execute(&mut *opt_out)
        .await
        .unwrap();

    let pool = db.pool().clone();
    let capture = tokio::spawn(async move { insert_capture_fixture(&pool, "racing").await });
    tokio::time::timeout(std::time::Duration::from_secs(4), async {
        while !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (
                SELECT FROM pg_catalog.pg_locks
                WHERE relation = 'event_store'::regclass
                  AND mode = 'RowExclusiveLock' AND NOT granted
             )",
        )
        .fetch_one(db.pool())
        .await
        .unwrap()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("capture reached the opt-out lock");
    opt_out.commit().await.unwrap();
    assert_eq!(capture.await.unwrap(), 4);
    db.close().await;
    test_db.close().await.unwrap();
}

/// Invalid identities and actors fail before any write; nothing is purged,
/// suppressed or receipted.
#[tokio::test]
async fn service_opt_out_rejects_invalid_identity_and_actor() {
    let Some((test_db, db)) = database().await else {
        return;
    };

    record_event(&db, &event(GUILD, MEMBER, "first_message"))
        .await
        .unwrap();

    for (guild, member, actor) in [
        ("not-a-snowflake", MEMBER, "operator:privacy-review"),
        (GUILD, "0", "operator:privacy-review"),
        (GUILD, MEMBER, ""),
        (GUILD, MEMBER, "has\ncontrol"),
    ] {
        assert!(
            opt_out_member(&db, guild, member, actor).await.is_err(),
            "{guild}/{member}/{actor:?} must be refused"
        );
    }
    assert!(opt_back_in(&db, GUILD, "bogus").await.is_err());

    let remaining: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE guild_id = $1 AND member_id = $2")
            .bind(GUILD)
            .bind(MEMBER)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(remaining, 1);
    let suppression: i64 = sqlx::query_scalar("SELECT count(*) FROM privacy_opt_outs")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(suppression, 0);
    let receipts: i64 = sqlx::query_scalar("SELECT count(*) FROM privacy_opt_out_audit")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(receipts, 0);

    db.close().await;
    test_db.close().await.unwrap();
}

/// Defaults are all-enabled; a stored triple round-trips per guild without
/// leaking across guilds.
#[tokio::test]
async fn analytics_settings_default_to_enabled_and_round_trip() {
    let Some((test_db, db)) = database().await else {
        return;
    };

    assert_eq!(
        analytics_settings(&db, GUILD).await.unwrap(),
        (true, true, true)
    );
    set_analytics_settings(&db, GUILD, false, true, false)
        .await
        .unwrap();
    assert_eq!(
        analytics_settings(&db, GUILD).await.unwrap(),
        (false, true, false)
    );
    assert_eq!(
        analytics_settings(&db, OTHER_GUILD).await.unwrap(),
        (true, true, true)
    );
    set_analytics_settings(&db, GUILD, true, true, true)
        .await
        .unwrap();
    assert_eq!(
        analytics_settings(&db, GUILD).await.unwrap(),
        (true, true, true)
    );
    assert!(analytics_settings(&db, "bogus").await.is_err());

    db.close().await;
    test_db.close().await.unwrap();
}

#[tokio::test]
async fn fixture_contract_requires_v1_and_replaces_all_rows(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some((db, mut reader)) = SteamDatabases::create().await? else {
        return Ok(());
    };
    let target = db.bot.pool();
    refresh(&mut reader, target, GUILD).await?;
    sqlx::raw_sql(include_str!("fixtures/steam_discord_activity.sql"))
        .execute(target)
        .await?;
    let rollup = include_str!("../../../sql/steam_activity_rollup.sql");
    let games = sqlx::query(rollup)
        .bind(GUILD)
        .bind(None::<i64>)
        .fetch_all(target)
        .await?;
    assert_eq!(games.len(), 2);
    let game = &games[0];
    assert_eq!(game.try_get::<i64, _>("steam_owners")?, 2);
    assert_eq!(game.try_get::<i64, _>("steam_recent_players")?, 1);
    assert_eq!(game.try_get::<i64, _>("discord_playing_owners")?, 1);
    assert_eq!(game.try_get::<i64, _>("discord_voice_seconds")?, 120);
    let members = sqlx::query(rollup)
        .bind(GUILD)
        .bind(10_i64)
        .fetch_all(target)
        .await?;
    assert_eq!(members.len(), 3);
    let member: String = members[1].try_get("discord_user_id")?;
    assert_eq!(member, "123456789012345678");
    let mode = ErasureMode::Execute { actor: "fixture" };
    erase_member(target, GUILD, &member, mode).await?;
    refresh(&mut reader, target, GUILD).await?;
    let refreshed = sqlx::query(rollup)
        .bind(GUILD)
        .bind(10_i64)
        .fetch_all(target)
        .await?;
    assert_eq!(refreshed[0].try_get::<i64, _>("steam_owners")?, 1);
    assert_eq!(refreshed[0].try_get::<i64, _>("discord_voice_seconds")?, 0);
    let incompatible = db.probe_incompatible_contract(&mut reader, GUILD).await?;
    assert_eq!(incompatible, (Err(RefreshError::Contract), 3));
    db.stage_local_privacy(GUILD).await?;
    assert!(db.refresh_matches(&mut reader, GUILD, &[SURVIVOR]).await?);
    db.relink_erased().await?;
    let relinked = [ERASED, SURVIVOR];
    assert!(db.refresh_matches(&mut reader, GUILD, &relinked).await?);
    assert!(db.refresh_guards_hold(&mut reader, GUILD).await?);
    db.opt_out_all().await?;
    assert!(db.refresh_matches(&mut reader, GUILD, &[]).await?);
    db.close(reader).await
}
