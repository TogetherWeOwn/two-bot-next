//! Two copies of the same made-up server, one left as it is and one with its old days packed. The bot's own readers,
//! retention, opt-out, erasure and server purge run on both. Every answer and every remaining row must match.
//!
//! `run.sh` builds `exp3467_aged` (55 days that end today) and starts these. The first 20 days are packed.

use experiment_3467::{blocks, Result, Scope, Store, TABLES};
use sqlx::{AssertSqlSafe, PgPool};
use std::collections::BTreeMap;
use time::{format_description::well_known::Rfc3339, Duration, OffsetDateTime};
use two_bot_cutover::{db::CutoverDb, member_erasure, privacy, retention};

/// 20 of the 55 days are old. No live reader goes back further than 30 days, except to the rows that stay.
const OLD_DAYS: i32 = 20;

struct Twins {
    plain: PgPool,
    packed: PgPool,
    store: Store,
    guild: String,
    first: String,
    hot: String,
}

fn url(name: &str) -> String {
    let port = std::env::var("PGPORT").expect("run.sh sets PGPORT");
    format!("postgres://agent_test@127.0.0.1:{port}/{name}?options[TimeZone]=UTC")
}

impl Twins {
    async fn new(name: &str) -> Result<Self> {
        let admin = PgPool::connect(&url("postgres")).await?;
        let mut pools = vec![];
        for side in ["plain", "packed"] {
            let copy = format!("exp3467_{name}_{side}");
            sqlx::raw_sql(AssertSqlSafe(format!("DROP DATABASE IF EXISTS {copy}")))
                .execute(&admin)
                .await?;
            sqlx::raw_sql(AssertSqlSafe(format!(
                "CREATE DATABASE {copy} TEMPLATE exp3467_aged"
            )))
            .execute(&admin)
            .await?;
            let pool = PgPool::connect(&url(&copy)).await?;
            // Erasure refuses to run unless one role owns the schema and its tables, as on the live server.
            sqlx::raw_sql("ALTER SCHEMA public OWNER TO agent_test")
                .execute(&pool)
                .await?;
            pools.push(pool);
        }
        let (packed, plain) = (pools.remove(1), pools.remove(0));
        let store = Store::open(&packed, Scope::Live).await?;
        let (guild, first, hot): (String, String, String) = sqlx::query_as(
            "SELECT min(guild_id), min(event_time)::date::text, (min(event_time)::date + $1)::text FROM event_store",
        )
        .bind(OLD_DAYS).fetch_one(&packed).await?;
        let twins = Self {
            plain,
            packed,
            store,
            guild,
            first,
            hot,
        };
        twins.pack().await?;
        assert_eq!(
            blocks(&twins.packed, &twins.guild).await?.len(),
            4,
            "20 old days in blocks of 5"
        );
        Ok(twins)
    }

    async fn pack(&self) -> Result<()> {
        self.store
            .pack(&self.packed, &self.guild, &self.first, &self.hot, 5)
            .await
    }

    /// Unpack everything, then compare every table of the two databases.
    async fn assert_same_rows(&self) -> Result<()> {
        self.store.thaw_all(&self.packed, &self.guild).await?;
        let (plain, packed) = (digests(&self.plain).await?, digests(&self.packed).await?);
        assert!(plain.len() > 100, "every table is compared");
        for (table, digest) in &plain {
            assert_eq!(Some(digest), packed.get(table), "{table} differs");
        }
        Ok(())
    }

    async fn members(&self) -> Result<Vec<String>> {
        Ok(
            sqlx::query_scalar("SELECT member_id FROM members WHERE guild_id = $1 ORDER BY 1")
                .bind(&self.guild)
                .fetch_all(&self.plain)
                .await?,
        )
    }

    /// Someone with many packed rows of every kind, and someone who joined and left.
    async fn leaving(&self) -> Result<[String; 2]> {
        let busiest = sqlx::query_scalar(
            "SELECT user_id FROM event_store WHERE event_time < $1::date AND user_id IS NOT NULL
             GROUP BY 1 ORDER BY count(DISTINCT event_type) DESC, count(*) DESC, 1 LIMIT 1",
        )
        .bind(&self.hot)
        .fetch_one(&self.plain)
        .await?;
        let left = sqlx::query_scalar(
            "SELECT member_id FROM events WHERE event_type = 'member_leave' AND occurred_at < $1::date ORDER BY id LIMIT 1",
        )
        .bind(&self.hot).fetch_one(&self.plain).await?;
        Ok([busiest, left])
    }
}

/// Row count and digest of every table. Receipts hold the clock and random IDs, so only their count is compared.
async fn digests(pool: &PgPool) -> Result<BTreeMap<String, String>> {
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT relname::text FROM pg_class WHERE relkind = 'r' AND relnamespace = 'public'::regnamespace AND relname <> 'packed_history'",
    )
    .fetch_all(pool).await?;
    let mut all = BTreeMap::new();
    for table in tables {
        let receipt = matches!(
            table.as_str(),
            "privacy_opt_outs"
                | "privacy_opt_out_audit"
                | "member_erasure_audit"
                | "music_member_erasure_fences"
                | "steam_member_erasure_fences"
        );
        let digest = if receipt {
            "''"
        } else {
            "COALESCE(md5(string_agg(t::text, E'\\n' ORDER BY t::text)), '')"
        };
        let value: String = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT count(*) || ' ' || {digest} FROM \"{table}\" t"
        )))
        .fetch_one(pool)
        .await?;
        all.insert(table, value);
    }
    Ok(all)
}

async fn mentions(pool: &PgPool, member: &str) -> Result<BTreeMap<&'static str, i64>> {
    let mut found = BTreeMap::new();
    for table in &TABLES {
        let sql = format!("SELECT count(*) FROM {} t WHERE t::text ~ $1", table.name);
        found.insert(
            table.name,
            sqlx::query_scalar(AssertSqlSafe(sql))
                .bind(format!("(^|[^0-9]){member}([^0-9]|$)"))
                .fetch_one(pool)
                .await?,
        );
    }
    Ok(found)
}

#[tokio::test(flavor = "multi_thread")]
async fn unpacking_gives_back_every_row() -> Result<()> {
    let twins = Twins::new("roundtrip").await?;
    for table in [
        "event_store",
        "community_facts",
        "operational_audit_log",
        "rollback_journal",
        "events",
        "xp_awards",
    ] {
        let sql = format!("SELECT count(*) FROM {table}");
        let count = |pool| sqlx::query_scalar::<_, i64>(AssertSqlSafe(sql.clone())).fetch_one(pool);
        assert!(
            count(&twins.packed).await? < count(&twins.plain).await?,
            "{table} was packed"
        );
    }
    twins.assert_same_rows().await?;
    // A row that comes back before the next run joins its old block.
    twins.pack().await?;
    let member = &twins.leaving().await?[0];
    assert!(
        twins
            .store
            .thaw_member(&twins.packed, &twins.guild, member)
            .await?
            > 0
    );
    twins.pack().await?;
    assert_eq!(blocks(&twins.packed, &twins.guild).await?.len(), 4);
    twins.assert_same_rows().await
}

#[tokio::test(flavor = "multi_thread")]
async fn live_readers_give_the_same_answers() -> Result<()> {
    let twins = Twins::new("reads").await?;
    let guild: u64 = twins.guild.parse()?;
    let now = OffsetDateTime::now_utc() - Duration::minutes(5);
    let members = twins.members().await?;
    let mut answers = vec![];
    for pool in [&twins.plain, &twins.packed] {
        two_bot_store::web::apply_web_contract(pool).await?;
        for member in members.iter().take(100) {
            sqlx::query("INSERT INTO steam_member_links (guild_id, discord_user_id, steam_id64, linked_at) VALUES ($1, $2, '1', now())")
                .bind(&twins.guild).bind(member).execute(pool).await?;
            sqlx::query("INSERT INTO steam_member_games (guild_id, discord_user_id, app_id, playtime_forever_min, playtime_2w_min) VALUES ($1, $2, 440, 10, 5)")
                .bind(&twins.guild).bind(member).execute(pool).await?;
        }
        let mut said = BTreeMap::new();
        for day in 0..30 {
            for (name, period) in [
                ("hour", two_bot::event_capture::RollupPeriod::Hour),
                ("day", two_bot::event_capture::RollupPeriod::Day),
            ] {
                let rows =
                    two_bot::event_capture::rollup(pool, guild, now - Duration::days(day), period)
                        .await?;
                said.insert(format!("rollup {day} {name}"), format!("{rows:?}"));
            }
        }
        use two_bot::home_stats::{self, Range};
        for range in [Range::Day, Range::Week, Range::Month] {
            said.insert(
                format!("home stats {range:?}"),
                format!("{:?}", home_stats::read(pool, guild, now, range).await?),
            );
        }
        let monday =
            now.date() - Duration::days(i64::from(now.weekday().number_days_from_monday()));
        for back in 1..=4 {
            let start = (monday - Duration::weeks(back)).midnight().assume_utc();
            let load = two_bot_core::community_store::ScorecardLoad {
                guild_id: twins.guild.clone(),
                classifier_version: "1".into(),
                week_start: start.format(&Rfc3339)?,
                week_end: (start + Duration::weeks(1)).format(&Rfc3339)?,
                watermark: i64::MAX,
                generated_at: now.format(&Rfc3339)?,
                recommendations_enabled: true,
                correction_cycles: 0,
            };
            said.insert(
                format!("scorecard {back}"),
                format!(
                    "{:?}",
                    two_bot_core::community_store::load_scorecard_inputs(pool, &load).await?
                ),
            );
        }
        let sessions = two_bot_cutover::gateway_session::GatewaySessionStore::new(
            pool.clone(),
            twins.guild.clone(),
            0,
        );
        let mut milestones: Vec<_> = sessions
            .milestones()
            .await?
            .into_iter()
            .map(|event| format!("{event:?}"))
            .collect();
        milestones.sort();
        said.insert("milestones".into(), milestones.concat());
        let steam: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT row(r.*)::text FROM ({}) r",
            include_str!("../../../sql/steam_activity_rollup.sql")
                .trim()
                .trim_end_matches(';')
                .replace(
                    "statement_timestamp()",
                    &format!("to_timestamp({})", now.unix_timestamp())
                ),
        )))
        .bind(&twins.guild)
        .bind(440i64)
        .fetch_all(pool)
        .await?;
        assert!(steam.len() > 1);
        said.insert("steam rollup".into(), steam.concat());
        for view in ["member_milestones", "funnel_daily", "funnel_by_source"] {
            let sql =
                format!("SELECT string_agg(v::text, E'\\n' ORDER BY v::text) FROM web_v1.{view} v");
            said.insert(
                view.into(),
                sqlx::query_scalar::<_, Option<String>>(AssertSqlSafe(sql))
                    .fetch_one(pool)
                    .await?
                    .expect("rows"),
            );
        }
        let funnel = two_bot_store::store::PgFunnelStore::new(pool.clone());
        let asked = members.clone();
        let memberships = tokio::task::spawn_blocking(move || {
            asked
                .iter()
                .map(|member| {
                    format!(
                        "{member} {:?}\n",
                        funnel
                            .membership_paged(guild, member.parse().expect("an ID"))
                            .map(|page| page.membership)
                    )
                })
                .collect::<String>()
        })
        .await?;
        said.insert("membership".into(), memberships);
        answers.push(said);
    }
    assert!(answers[0].len() > 70);
    assert!(
        answers[0]["rollup 20 day"].len() > 100 && answers[0]["scorecard 2"].len() > 1_000,
        "the readers found rows"
    );
    for (question, answer) in &answers[0] {
        assert_eq!(answer, &answers[1][question], "{question}");
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_packed_message_reads_the_same() -> Result<()> {
    let twins = Twins::new("message").await?;
    let columns: Vec<String> = sqlx::query_scalar(
        "SELECT format('%L, t.%I::text', attname, attname) FROM pg_attribute WHERE attrelid = 'event_store'::regclass AND attnum > 0 AND NOT attisdropped",
    )
    .fetch_all(&twins.plain).await?;
    let halves: Vec<_> = columns
        .chunks(20)
        .map(|part| format!("jsonb_build_object({})", part.join(", ")))
        .collect();
    let wanted: Vec<(String, serde_json::Value)> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT t.message_id, jsonb_strip_nulls({}) FROM event_store t WHERE t.event_type = 'MESSAGE_CREATE' AND t.event_time < $1::date ORDER BY t.id",
        halves.join(" || "),
    )))
    .bind(&twins.hot).fetch_all(&twins.plain).await?;
    assert!(wanted.len() > 1_000);
    for (message, row) in wanted.iter().step_by(40) {
        let found = twins
            .store
            .message(&twins.packed, &twins.guild, message)
            .await?;
        assert!(
            found
                .iter()
                .any(|cells| serde_json::to_value(cells).ok().as_ref() == Some(row)),
            "{message}"
        );
    }
    let missing = (wanted[0].0.parse::<u64>()? + 1).to_string();
    assert!(twins
        .store
        .message(&twins.packed, &twins.guild, &missing)
        .await?
        .is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn retention_deletes_the_same_rows() -> Result<()> {
    for (name, policy) in [
        ("old_policy", None),
        ("v12_policy", Some("2026-01-01T00:00:00Z")),
    ] {
        let twins = Twins::new(name).await?;
        let policy = retention::V12Cutover::from_setting(policy);
        assert!(
            twins
                .store
                .thaw_for_retention(&twins.packed, &twins.guild)
                .await?
                > 0
        );
        // Together, so no row crosses its limit between the two.
        let run = |pool| {
            retention::run_retention_with_cutover(pool, retention::RetentionMode::Execute, policy)
        };
        let (plain, packed) = tokio::join!(run(&twins.plain), run(&twins.packed));
        let (plain, packed) = (
            plain.map_err(|error| format!("{error:?}"))?,
            packed.map_err(|error| format!("{error:?}"))?,
        );
        let deleted = |report: &retention::RetentionReport| {
            (
                report.presence_raw_deleted,
                report.voice_raw_deleted,
                report.audit_cache_deleted,
                report.analytics_raw_deleted,
            )
        };
        assert_eq!(deleted(&plain), deleted(&packed), "{name}");
        let old = deleted(&plain);
        assert_eq!(
            name == "old_policy",
            old.0 > 0 && old.1 > 1_000 && old.2 > 50 && old.3 > 1_000,
            "{name} {old:?}"
        );
        twins.pack().await?;
        twins.assert_same_rows().await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_member_who_asks_leaves_nothing_in_a_block() -> Result<()> {
    let twins = Twins::new("erase").await?;
    for member in twins.leaving().await? {
        for pool in [&twins.plain, &twins.packed] {
            if std::ptr::eq(pool, &twins.packed) {
                assert!(twins.store.thaw_member(pool, &twins.guild, &member).await? > 0);
            }
            privacy::opt_out_member(
                &CutoverDb::from_pool(pool.clone()),
                &twins.guild,
                &member,
                "experiment",
            )
            .await?;
        }
        twins.pack().await?;
        twins
            .store
            .thaw_member(&twins.packed, &twins.guild, &member)
            .await?;
        let mut counts = vec![];
        for pool in [&twins.plain, &twins.packed] {
            counts.push(
                member_erasure::erase_member(
                    pool,
                    &twins.guild,
                    &member,
                    member_erasure::ErasureMode::Execute {
                        actor: "experiment",
                    },
                )
                .await?,
            );
        }
        assert_eq!(counts[0], counts[1]);
        twins.pack().await?;
        assert_eq!(
            twins
                .store
                .thaw_member(&twins.packed, &twins.guild, &member)
                .await?,
            0,
            "no block names the member"
        );
        twins.store.thaw_all(&twins.packed, &twins.guild).await?;
        assert_eq!(
            mentions(&twins.packed, &member).await?,
            mentions(&twins.plain, &member).await?
        );
        assert_eq!(
            mentions(&twins.packed, &member)
                .await?
                .values()
                .sum::<i64>(),
            0,
            "nothing names the member"
        );
        twins.pack().await?;
    }
    twins.assert_same_rows().await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_removed_server_takes_its_blocks_along() -> Result<()> {
    let twins = Twins::new("purge").await?;
    for pool in [&twins.plain, &twins.packed] {
        assert!(retention::handle_guild_delete(pool, &twins.guild, None).await?);
        retention::run_retention_with_cutover(
            pool,
            retention::RetentionMode::Execute,
            Default::default(),
        )
        .await
        .map_err(|error| format!("{error:?}"))?;
    }
    twins
        .store
        .forget_guild(&twins.packed, &twins.guild)
        .await?;
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM event_store WHERE guild_id = $1")
        .bind(&twins.guild)
        .fetch_one(&twins.packed)
        .await?;
    assert_eq!(
        (left, blocks(&twins.packed, &twins.guild).await?.len()),
        (0, 0)
    );
    twins.assert_same_rows().await
}
