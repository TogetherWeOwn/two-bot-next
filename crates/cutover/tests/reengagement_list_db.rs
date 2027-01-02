//! Same effective-options guard as raid_list_db tests; owned schema only.
//! The reengagement query is the inactivity selector's quiet members for one
//! guild: row-for-row what `flag_inactive` selects, guild-scoped, read-only
//! (no `member_inactive` events, no `inactive_flagged_at` projection).
use sqlx::{
    postgres::{PgConnectOptions, PgPoolOptions},
    ConnectOptions,
};
use std::str::FromStr;
use two_bot_core::analytics_family::AnalyticsCategory;
use two_bot_core::database_tls::{connect_options, TlsPolicy};
use two_bot_core::funnel::{format_iso_millis, parse_iso_millis};
use two_bot_core::gateway_funnel::{ActivityTouch, FunnelBatch};
use two_bot_core::gateway_session::GatewaySession;
use two_bot_core::inactivity::{
    parse_reengagement_csv, render_reengagement_csv, InactivityOutcome,
};
use two_bot_core::inactivity_store::run_sweep;
use two_bot_cutover::gateway_session::GatewaySessionStore;
use two_bot_cutover::reengagement::list_reengagement;
use two_bot_cutover::staging_migrate::MIGRATOR;
use two_bot_testsupport::TestDatabase;

fn test_options(url: &str) -> Result<PgConnectOptions, &'static str> {
    if url.contains(['?', '#']) {
        return Err("no test URL overrides");
    }
    if !(url.starts_with("postgres://agent_test:@") || url.starts_with("postgresql://agent_test:@"))
    {
        return Err("explicit empty test password required");
    }
    let options = connect_options(url, TlsPolicy::LocalOnly).map_err(|_| "invalid test URL")?;
    if options.get_host() != "agent-testdb"
        || options.get_port() != 5432
        || options.get_socket().is_some()
        || options.get_username() != "agent_test"
        || options.get_options().is_some()
        || !matches!(
            options.get_database(),
            Some("agent_test" | "two_bot_test_ci")
        )
        || options
            .to_url_lossy()
            .password()
            .is_some_and(|p| !p.is_empty())
    {
        return Err("test-container target only");
    }
    Ok(options.password(""))
}

#[test]
fn database_guard_refuses_staging_production_and_override_targets() {
    assert!(test_options("postgres://agent_test:@agent-testdb:5432/agent_test").is_ok());
    for url in [
        "postgres://agent_test:@staging:5432/agent_test",
        "postgres://agent_test:@agent-testdb:5432/production",
        "postgres://agent_test:secret@agent-testdb:5432/agent_test",
        "postgres://agent_test:@agent-testdb:5432/agent_test?host=production",
        "postgres://agent_test:@agent-testdb:5432/agent_test#fragment",
    ] {
        assert!(test_options(url).is_err());
    }
}

const GUILD: &str = "100000000000000010";
const OTHER_GUILD: &str = "100000000000000011";
const NOW: &str = "2026-09-07T00:00:00.000Z";

struct SeedMember<'a> {
    guild: &'a str,
    member: &'a str,
    joined_at: Option<&'a str>,
    last_active_at: Option<&'a str>,
    flagged_at: Option<&'a str>,
    is_bot: bool,
    left_at: Option<&'a str>,
}

async fn seed_member(pool: &sqlx::PgPool, seed: SeedMember<'_>) {
    sqlx::query(
        "INSERT INTO members (guild_id, member_id, joined_at, last_active_at, inactive_flagged_at, is_bot, left_at)
         VALUES ($1, $2, $3::timestamptz, $4::timestamptz, $5::timestamptz, $6, $7::timestamptz)",
    )
    .bind(seed.guild)
    .bind(seed.member)
    .bind(seed.joined_at)
    .bind(seed.last_active_at)
    .bind(seed.flagged_at)
    .bind(seed.is_bot)
    .bind(seed.left_at)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn list_is_guild_scoped_selector_shaped_and_read_only() {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("explicit test-container URL required");
    let options = test_options(&url).expect("refusing non-test database");
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options.clone())
        .await
        .expect("agent-testdb connection");
    let schema = format!(
        "reengage12141_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    assert!(
        schema.len() <= 63
            && schema
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    );
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await
        .unwrap();
    let path = schema.clone();
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .after_connect(move |c, _| {
            let path = path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path', $1, false)")
                    .bind(path)
                    .execute(c)
                    .await?;
                Ok(())
            })
        })
        .connect_with(options)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../migrations/0001_funnel.sql"))
        .execute(&pool)
        .await
        .unwrap();
    seed_member(
        &pool,
        SeedMember {
            guild: GUILD,
            member: "100000000000000001",
            joined_at: Some("2026-07-01T00:00:00.000Z"),
            last_active_at: None,
            flagged_at: None,
            is_bot: false,
            left_at: None,
        },
    )
    .await;
    seed_member(
        &pool,
        SeedMember {
            guild: GUILD,
            member: "100000000000000002",
            joined_at: Some("2026-06-01T00:00:00.000Z"),
            last_active_at: Some("2026-07-01T00:00:00.000Z"),
            flagged_at: Some("2026-08-08T00:00:00.000Z"),
            is_bot: false,
            left_at: None,
        },
    )
    .await;
    seed_member(
        &pool,
        SeedMember {
            guild: GUILD,
            member: "100000000000000003",
            joined_at: Some("2026-07-01T00:00:00.000Z"),
            last_active_at: Some("2026-09-06T00:00:00.000Z"),
            flagged_at: None,
            is_bot: false,
            left_at: None,
        },
    )
    .await;
    seed_member(
        &pool,
        SeedMember {
            guild: GUILD,
            member: "100000000000000004",
            joined_at: Some("2026-07-01T00:00:00.000Z"),
            last_active_at: None,
            flagged_at: None,
            is_bot: true,
            left_at: None,
        },
    )
    .await;
    seed_member(
        &pool,
        SeedMember {
            guild: GUILD,
            member: "100000000000000005",
            joined_at: Some("2026-07-01T00:00:00.000Z"),
            last_active_at: None,
            flagged_at: None,
            is_bot: false,
            left_at: Some("2026-08-01T00:00:00.000Z"),
        },
    )
    .await;
    seed_member(
        &pool,
        SeedMember {
            guild: GUILD,
            member: "100000000000000006",
            joined_at: Some("2026-07-01T00:00:00.000Z"),
            last_active_at: None,
            flagged_at: Some("2026-09-06T00:00:00.000Z"),
            is_bot: false,
            left_at: None,
        },
    )
    .await;
    seed_member(
        &pool,
        SeedMember {
            guild: OTHER_GUILD,
            member: "100000000000000007",
            joined_at: Some("2026-07-01T00:00:00.000Z"),
            last_active_at: None,
            flagged_at: None,
            is_bot: false,
            left_at: None,
        },
    )
    .await;
    seed_member(
        &pool,
        SeedMember {
            guild: GUILD,
            member: "100000000000000008",
            joined_at: None,
            last_active_at: None,
            flagged_at: None,
            is_bot: false,
            left_at: None,
        },
    )
    .await;

    let rows = list_reengagement(&pool, GUILD, NOW, 14).await.unwrap();
    let ids: Vec<_> = rows.iter().map(|r| r.member_id.as_str()).collect();
    assert_eq!(ids, ["100000000000000001", "100000000000000002"]);
    assert!(rows
        .iter()
        .all(|r| r.guild_id == GUILD && r.occurred_at == NOW && r.threshold_days == 14));
    let csv = render_reengagement_csv(&InactivityOutcome {
        flagged: rows.clone(),
    })
    .unwrap();
    assert_eq!(parse_reengagement_csv(&csv).unwrap(), rows);
    let other = list_reengagement(&pool, OTHER_GUILD, NOW, 14)
        .await
        .unwrap();
    assert_eq!(other.len(), 1);
    assert_eq!(other[0].member_id, "100000000000000007");
    let empty = list_reengagement(&pool, "100000000000000012", NOW, 14)
        .await
        .unwrap();
    assert!(empty.is_empty());
    let empty_csv = render_reengagement_csv(&InactivityOutcome { flagged: empty }).unwrap();
    assert_eq!(
        empty_csv.lines().next().unwrap(),
        "guild_id,member_id,occurred_at,threshold_days"
    );
    assert!(parse_reengagement_csv(&empty_csv).unwrap().is_empty());
    assert!(list_reengagement(&pool, GUILD, "invalid", 14)
        .await
        .is_err());
    let (events, flagged): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM events), (SELECT COUNT(*) FROM members WHERE inactive_flagged_at IS NOT NULL)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (events, flagged),
        (0, 2),
        "no events recorded; only the two seeded flag rows (...002, ...006) remain"
    );
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
}

/// The sweep flags a quiet spell once. The list hides the member while that
/// flag is recent and shows them once it is older than the cutoff, until they
/// are active again.
#[tokio::test]
async fn long_quiet_member_is_listed_after_one_flag_until_they_return() {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        eprintln!("skipping reengagement list test: TWO_TEST_DATABASE_URL not set");
        return;
    };
    let database = TestDatabase::create(&url, &MIGRATOR).await.unwrap();
    let pool = database.pool();
    let gateway = GatewaySessionStore::new(pool.clone(), GUILD.into(), 0);
    let start = parse_iso_millis("2026-01-15T12:00:00.000Z").unwrap();
    let day = |n: i64| format_iso_millis(start + n * 86_400_000);
    let active = async |n: i64| {
        let session = GatewaySession {
            session_id: "fixture-session".into(),
            sequence: n.unsigned_abs() + 1,
            resume_url: "wss://gateway.discord.gg".into(),
            updated_at_ms: start,
        };
        let batch = FunnelBatch {
            activity: vec![ActivityTouch {
                guild_id: GUILD.parse().unwrap(),
                member_id: 100_000_000_000_000_001,
                at: day(n),
                family: AnalyticsCategory::Activity,
            }],
            ..Default::default()
        };
        gateway.commit_dispatch(&session, batch).await.unwrap();
    };
    let sweep = async |n: i64| run_sweep(pool, &day(n), 14).await.unwrap().flagged.len();
    let listed = async |n: i64| {
        let rows = list_reengagement(pool, GUILD, &day(n), 14).await.unwrap();
        rows.len()
    };
    let flags = async || {
        sqlx::query_as::<_, (i64, bool)>(
            "SELECT (SELECT COUNT(*) FROM events WHERE event_type = 'member_inactive'),
                    (SELECT inactive_flagged_at = $1::timestamptz FROM members)",
        )
        .bind(day(15))
        .fetch_one(pool)
        .await
        .unwrap()
    };
    let one_flag_from_day_15 = (1, true);

    active(0).await;
    assert_eq!(sweep(15).await, 1);
    assert_eq!(flags().await, one_flag_from_day_15);
    for n in [15, 29] {
        assert_eq!(listed(n).await, 0, "day {n}: recent flag");
    }
    for n in [30, 45, 60] {
        assert_eq!(listed(n).await, 1, "day {n}: old flag");
        assert_eq!(sweep(n).await, 0, "day {n}: same spell");
        assert_eq!(flags().await, one_flag_from_day_15, "day {n}");
        assert_eq!(listed(n).await, 1, "day {n}: after the sweep");
    }
    active(61).await;
    for n in [61, 75] {
        assert_eq!(listed(n).await, 0, "day {n}: active again");
        assert_eq!(sweep(n).await, 0, "day {n}: next spell not started");
    }
    assert_eq!(flags().await, one_flag_from_day_15);
    database.close().await.unwrap();
}
