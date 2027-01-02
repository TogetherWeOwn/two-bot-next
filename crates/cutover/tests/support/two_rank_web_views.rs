//! Migration 0515 reaches the website views through the real runner binary.
//! No test here applies the new view SQL to the upgraded database before 0515 did.

use super::{manifest, pending_list, snapshot_plan_manifest, Fixture, RunExpect, TestResult};
use sqlx::{migrate::Migrator, postgres::PgPoolOptions, Connection, PgConnection, PgPool};
use two_bot_core::{database_roles, RankRole, RosterMember};
use two_bot_cutover::staging_migrate::Chain;

const VERSION: i64 = 515;
/// 0516 also replaces a website view where it exists, so it is pending with 0515.
const PENDING: [i64; 2] = [VERSION, 516];
const GUILD: &str = "guild-two-ranks";
const VIEWS: [&str; 3] = ["rank_counts", "rank_ladder", "members"];
const FIVE_RANKS: &str = include_str!("../fixtures/web_v1_five_ranks.sql");

struct Planned {
    pending: Vec<i64>,
    store_pending: Vec<i64>,
    hashes: (String, String),
    artifact: String,
}

async fn plan(fx: &Fixture) -> Planned {
    let ro = fx.url(&fx.rologin, &fx.database);
    let (code, out, err) = fx
        .run(
            "--plan",
            Some(ro),
            &fx.host,
            &fx.database,
            RunExpect::default(),
        )
        .await;
    assert_eq!(code, 0, "{err}");
    let plan = manifest(&out);
    let hash = |key: &str| plan[key].as_str().expect("plan hash").to_owned();
    Planned {
        pending: pending_list(&plan["pending_before"]),
        store_pending: pending_list(&plan["pending_store_before"]),
        hashes: (
            hash("plan_manifest_sha256"),
            hash("store_plan_manifest_sha256"),
        ),
        artifact: snapshot_plan_manifest(&out),
    }
}

async fn apply(fx: &Fixture, plan: &Planned) -> (i32, String) {
    let list = |versions: &[i64]| {
        let versions: Vec<_> = versions.iter().map(i64::to_string).collect();
        versions.join(",")
    };
    let member = fx.url(&fx.mlogin, &fx.database);
    let (code, out, err) = fx
        .run(
            "--apply",
            Some(member),
            &fx.host,
            &fx.database,
            RunExpect::bound(
                Some(&list(&plan.pending)),
                Some(&list(&plan.store_pending)),
                (&plan.hashes.0, &plan.hashes.1, "424240", &plan.artifact),
            ),
        )
        .await;
    (code, out + &err)
}

async fn service_groups(admin: &mut PgConnection) -> TestResult {
    for group in ["two_bot_runtime", "two_web_reader"] {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DO $$ BEGIN CREATE ROLE {group} NOLOGIN;
             EXCEPTION WHEN duplicate_object OR unique_violation THEN NULL; END $$"
        )))
        .execute(&mut *admin)
        .await?;
    }
    Ok(())
}

async fn role_pool(fx: &Fixture, role: &'static str) -> Result<PgPool, sqlx::Error> {
    PgPoolOptions::new()
        .max_connections(1)
        .after_connect(move |conn, _| {
            Box::pin(async move {
                sqlx::raw_sql(sqlx::AssertSqlSafe(format!("SET ROLE {role}")))
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect_with(super::admin_options(&fx.host, &fx.database))
        .await
}

type Card = (String, Option<i32>, Option<i32>);

async fn cards(reader: &PgPool) -> Result<Vec<Card>, sqlx::Error> {
    sqlx::query_as("SELECT rank_key, member_count, holders_count FROM web_v1.rank_counts")
        .fetch_all(reader)
        .await
}

fn card(key: &str, members: Option<i32>, holders: Option<i32>) -> Card {
    (key.to_owned(), members, holders)
}

async fn ladder(reader: &PgPool) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT rank_key FROM web_v1.rank_ladder ORDER BY rank_key")
        .fetch_all(reader)
        .await
}

async fn profiles(reader: &PgPool) -> Result<Vec<(String, Option<String>)>, sqlx::Error> {
    sqlx::query_as("SELECT member_id, rank_key FROM web_v1.members ORDER BY member_id")
        .fetch_all(reader)
        .await
}

/// Owner, grants, options and columns of the three views.
async fn contract_shape(conn: &mut PgConnection) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT concat_ws('|', c.relname, c.oid, pg_get_userbyid(c.relowner), c.relacl::text,
                          c.reloptions::text, string_agg(format('%s:%s:%s', a.attnum, a.attname,
                          format_type(a.atttypid, a.atttypmod)), ',' ORDER BY a.attnum))
         FROM pg_class c JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0
         WHERE c.relnamespace = 'web_v1'::regnamespace AND c.relname = ANY($1)
         GROUP BY c.oid ORDER BY c.relname",
    )
    .bind(VIEWS)
    .fetch_all(conn)
    .await
}

async fn stored_rows(conn: &mut PgConnection) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT to_jsonb(t)::text FROM public.rank_ladder t
         UNION ALL SELECT to_jsonb(t)::text FROM public.rank_snapshots t
         UNION ALL SELECT to_jsonb(t)::text FROM public.member_ranks t
         UNION ALL SELECT to_jsonb(t)::text FROM public.members t ORDER BY 1",
    )
    .fetch_all(conn)
    .await
}

async fn definitions(pool: &PgPool) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT pg_get_viewdef(format('web_v1.%I', name)::regclass) FROM unnest($1) AS name",
    )
    .bind(VIEWS)
    .fetch_all(pool)
    .await
}

/// A database without 0515 and 0516, with every reviewed owner and grant.
async fn seed_five_ranks(
    fx: &Fixture,
    admin: &mut PgConnection,
    migrator: &PgPool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    for chain in [Chain::Cutover, Chain::Store] {
        let mut before = Migrator::with_migrations(
            chain
                .migrator()?
                .iter()
                .filter(|m| m.version != VERSION && m.version != 516)
                .cloned()
                .collect(),
        );
        before.dangerous_set_table_name(chain.table());
        before.run(migrator).await?;
    }
    sqlx::raw_sql(include_str!("../../../../sql/web_v1.sql"))
        .execute(&mut *admin)
        .await?;
    service_groups(admin).await?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(database_roles::plan()))
        .execute(&mut *admin)
        .await?;
    sqlx::raw_sql(FIVE_RANKS).execute(migrator).await?;

    let runtime = role_pool(fx, "two_bot_runtime").await?;
    for (member, rank) in [
        ("m-1", Some("prospect")),
        ("m-2", Some("member")),
        ("m-3", Some("soldier")),
        ("m-4", Some("legend")),
        ("m-5", None),
    ] {
        sqlx::query("INSERT INTO members (guild_id, member_id, is_bot) VALUES ($1, $2, FALSE)")
            .bind(GUILD)
            .bind(member)
            .execute(&runtime)
            .await?;
        sqlx::query("INSERT INTO member_ranks VALUES ($1, $2, $3, '2026-12-01T00:00:00.000Z')")
            .bind(GUILD)
            .bind(member)
            .bind(rank)
            .execute(&runtime)
            .await?;
    }
    // Prospect has no snapshot yet, so its card must stay without a number.
    sqlx::query(
        "INSERT INTO rank_snapshots (guild_id, rank_key, member_count, holders_count, snapshot_at)
         SELECT $1, key, 7, 9, $2 FROM unnest(ARRAY['member', 'soldier', 'legend']) AS key",
    )
    .bind(GUILD)
    .bind(two_bot_core::now_iso())
    .execute(&runtime)
    .await?;
    runtime.close().await;
    Ok(())
}

pub async fn upgrade() -> TestResult {
    let fx = Fixture::new().await?;
    let migrator = fx.migrator_pool().await?;
    let mut admin = fx.scratch().await?;
    seed_five_ranks(&fx, &mut admin, &migrator).await?;
    let reader = role_pool(&fx, "two_web_reader").await?;
    let audit = PgPool::connect_with(super::admin_options(&fx.host, &fx.database)).await?;

    let shape = contract_shape(&mut admin).await?;
    let rows = stored_rows(&mut admin).await?;
    let findings = database_roles::verify(&audit).await?;
    let five = vec![
        card("prospect", None, None),
        card("member", Some(7), Some(9)),
        card("soldier", Some(7), Some(9)),
        card("veteran", None, None),
        card("legend", Some(7), Some(9)),
    ];
    assert_eq!(cards(&reader).await?, five);
    assert_eq!(ladder(&reader).await?.len(), 5);

    let planned = plan(&fx).await;
    assert_eq!(planned.pending, PENDING);
    assert!(planned.store_pending.is_empty());

    // The migration role may replace only its own views. Another owner stops
    // the whole step, and with it the deploy.
    let owner = |role: &str| {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "ALTER VIEW web_v1.members OWNER TO {role}"
        )))
    };
    owner(&fx.outsider).execute(&mut admin).await?;
    let (code, output) = apply(&fx, &planned).await;
    assert_ne!(code, 0, "{output}");
    assert!(output.contains("must be owner of view members"), "{output}");
    assert_eq!(cards(&reader).await?, five);
    owner("two_bot_migrator").execute(&mut admin).await?;
    assert_eq!(contract_shape(&mut admin).await?, shape);
    assert_eq!(plan(&fx).await.pending, PENDING);

    let (code, output) = apply(&fx, &planned).await;
    assert_eq!(code, 0, "{output}");
    assert!(plan(&fx).await.pending.is_empty());

    assert_eq!(
        cards(&reader).await?,
        [
            card("prospect", None, None),
            card("member", Some(7), Some(9))
        ]
    );
    assert_eq!(ladder(&reader).await?, ["member", "prospect"]);
    let profile = |id: &str, rank: Option<&str>| (id.to_owned(), rank.map(str::to_owned));
    assert_eq!(
        profiles(&reader).await?,
        [
            profile("m-1", Some("prospect")),
            profile("m-2", Some("member")),
            profile("m-3", None),
            profile("m-4", None),
            profile("m-5", None),
        ]
    );
    assert_eq!(contract_shape(&mut admin).await?, shape);
    assert_eq!(stored_rows(&mut admin).await?, rows);
    assert_eq!(database_roles::verify(&audit).await?, findings);

    // Both contract files must define exactly what the migrations left. A later
    // edit to one of these views needs its own migration to reach production.
    let voice = "SELECT pg_get_viewdef('web_v1.member_voice_seeding'::regclass)";
    let migrated = definitions(&migrator).await?;
    let migrated_voice: String = sqlx::query_scalar(voice).fetch_one(&migrator).await?;
    two_bot_core::apply_web_contract(&migrator).await?;
    assert_eq!(definitions(&migrator).await?, migrated);
    two_bot_store::apply_web_contract(&migrator).await?;
    assert_eq!(definitions(&migrator).await?, migrated);
    let replayed_voice: String = sqlx::query_scalar(voice).fetch_one(&migrator).await?;
    assert_eq!(replayed_voice, migrated_voice);

    publish(&fx, &reader).await?;
    let retired: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM public.rank_snapshots
         WHERE rank_key IN ('soldier', 'legend') AND (member_count, holders_count) = (7, 9)",
    )
    .fetch_one(&mut admin)
    .await?;
    assert_eq!(retired, 2, "publication must leave the retired rows alone");

    for pool in [reader, audit, migrator] {
        pool.close().await;
    }
    admin.close().await?;
    fx.finish().await
}

/// One ordinary rank publication as the runtime role, read back as the website.
async fn publish(fx: &Fixture, reader: &PgPool) -> TestResult {
    let member = |id: &str, roles: &[&str]| RosterMember {
        user_id: id.to_owned(),
        is_bot: false,
        roles: roles.iter().map(|role| (*role).to_owned()).collect(),
    };
    let role = |key: &str, id: &str| RankRole {
        key: two_bot_core::RankKey::parse(key).expect("published rank"),
        role_id: id.to_owned(),
    };
    let snapshot = two_bot_core::build_community_snapshot(
        &[
            member("m-1", &["10"]),
            member("m-2", &["20"]),
            member("m-3", &["10", "20"]),
            member("m-4", &[]),
        ],
        &[role("prospect", "10"), role("member", "20")],
        &[],
    )
    .expect("complete snapshot");
    let runtime = role_pool(fx, "two_bot_runtime").await?;
    two_bot_core::write_rank_snapshot(&runtime, GUILD, &two_bot_core::now_iso(), &snapshot).await?;
    runtime.close().await;
    assert_eq!(
        cards(reader).await?,
        [
            card("prospect", Some(1), Some(2)),
            card("member", Some(2), Some(2))
        ]
    );
    Ok(())
}

pub async fn fresh() -> TestResult {
    let fx = Fixture::new().await?;
    let mut admin = fx.scratch().await?;
    let planned = plan(&fx).await;
    assert!(planned.pending.contains(&VERSION));
    let (code, output) = apply(&fx, &planned).await;
    assert_eq!(code, 0, "{output}");
    let absent: bool = sqlx::query_scalar("SELECT to_regnamespace('web_v1') IS NULL")
        .fetch_one(&mut admin)
        .await?;
    assert!(absent, "0515 must not install a partial contract");

    // The provisioning order of docs/database-roles.md: contract, then grants.
    sqlx::raw_sql(include_str!("../../../../sql/web_v1.sql"))
        .execute(&mut admin)
        .await?;
    service_groups(&mut admin).await?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(database_roles::plan()))
        .execute(&mut admin)
        .await?;
    let reader = role_pool(&fx, "two_web_reader").await?;
    assert_eq!(
        cards(&reader).await?,
        [card("prospect", None, None), card("member", None, None)]
    );
    assert_eq!(ladder(&reader).await?, ["member", "prospect"]);
    publish(&fx, &reader).await?;
    reader.close().await;
    admin.close().await?;
    fx.finish().await
}
