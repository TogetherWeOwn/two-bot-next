//! Privacy-control acceptance against a migrated disposable database.
//!
//! Failing-first contract for `/privacy opt-out` + per-guild analytics toggles.
//! Every test below MUST FAIL on the current head because the storage contract
//! does not exist yet: `privacy_opt_outs`, `guild_analytics_settings` and
//! `privacy_opt_out_audit` have no migration, and `record_event` performs no
//! suppression or toggle check. The Builder implements on this branch and must
//! not edit this file.
//!
//! Failing command (controller):
//! ```sh
//! TWO_TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/two_bot_test_ci \
//!   python3 scripts/cargo_cache.py run -- test -p two-bot-cutover --test privacy_opt_out
//! ```
//! Expected pre-implementation failure: each test errors with
//! `relation "privacy_opt_outs" (or "guild_analytics_settings" /
//! "privacy_opt_out_audit") does not exist`, proving the contract is absent.
//! `record_event` additionally persists suppressed writes today, so count
//! assertions would fail even with the tables present but the gating unwired.
//!
//! What these tests pin (parent acceptance criteria):
//! 1. Opt-out purges the member's event-store rows AND installs a guild-scoped
//!    suppression entry; later per-user writes for that pair are dropped.
//! 2. Aggregate counters keep counting (other members' rows still persist and
//!    guild totals still increment).
//! 3. Guild scoping: other guilds and other members are byte-equivalent
//!    survivors; suppression is never global.
//! 4. Per-guild analytics toggles disable presence / activity / voice ingestion
//!    per guild, independently per category.
//! 5. Exactly one audit row per opt-out/purge, written atomically with the
//!    purge + suppression (rollback on audit failure).
//! 6. Re-enable (opt-back-in) restores persistence; defaults (no rows) match
//!    current behavior.
//!
//! Coverage limits (stated, not silent): these SQL-store tests simulate the
//! opt-out service with explicit SQL (`INSERT` suppression, `DELETE` purge,
//! `INSERT` audit) because no `/privacy` command, service function or migration
//! exists yet. They do not invoke gateway presence/voice dispatch
//! (`crates/bot/src/gateway.rs`), `command_runtime.rs` (no `/privacy` command),
//! `PgFunnelStore` / `onboarding_store` / invite snapshots / `record_earliest` /
//! `touch_activity` / `mark_bot` producer paths, or `backfill.rs` replay
//! producers. Until every producer checks suppression/toggles, erased data may
//! be recreated by an uncovered path. Gateway-level dispatch fixtures must prove
//! disabled categories are not ingested at runtime.

use two_bot_core::database_tls::TlsPolicy;
use two_bot_core::voice_seeding_store::{
    leaderboard_opted_out, set_leaderboard_opt_out, support_coverage, HideSource,
};
use two_bot_cutover::db::{record_event, CutoverDb, FunnelWrite};
use two_bot_testsupport::TestDatabase;

const GUILD_A: &str = "1545644954272137297";
const GUILD_B: &str = "1545644954272137298";
const MEMBER_A: &str = "123456789012345678";
const MEMBER_B: &str = "123456789012345679";

async fn database() -> Option<(TestDatabase, CutoverDb)> {
    let base_url = match std::env::var("TWO_TEST_DATABASE_URL") {
        Ok(url) => url,
        Err(_) => {
            assert_ne!(
                std::env::var("GITHUB_ACTIONS").as_deref(),
                Ok("true"),
                "CI must configure the privacy opt-out database suite"
            );
            eprintln!("SKIP privacy opt-out integration: TWO_TEST_DATABASE_URL not set");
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

fn event(guild: &str, member: &str, event_type: &str, at: &str) -> FunnelWrite {
    FunnelWrite {
        member_id: Some(member.to_owned()),
        guild_id: guild.to_owned(),
        event_type: event_type.to_owned(),
        occurred_at: at.to_owned(),
        source: "privacy-fixture".to_owned(),
        metadata: Some("{}".to_owned()),
    }
}

async fn event_count(db: &CutoverDb, guild: &str, member: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM events WHERE guild_id = $1 AND member_id = $2")
        .bind(guild)
        .bind(member)
        .fetch_one(db.pool())
        .await
        .unwrap()
}

async fn guild_event_count(db: &CutoverDb, guild: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM events WHERE guild_id = $1")
        .bind(guild)
        .fetch_one(db.pool())
        .await
        .unwrap()
}

async fn member_row_count(db: &CutoverDb, guild: &str, member: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM members WHERE guild_id = $1 AND member_id = $2")
        .bind(guild)
        .bind(member)
        .fetch_one(db.pool())
        .await
        .unwrap()
}

async fn opt_out(db: &CutoverDb, guild: &str, member: &str) {
    sqlx::query("INSERT INTO privacy_opt_outs (guild_id, member_id) VALUES ($1, $2)")
        .bind(guild)
        .bind(member)
        .execute(db.pool())
        .await
        .expect("guild-scoped opt-out table must exist");
}

/// A guild/member suppression key must stop future event-store writes only for
/// that pair, including the members projection. No suppression means today's
/// event persistence stays enabled.
#[tokio::test]
async fn suppressed_member_event_write_is_dropped_only_for_the_matching_guild() {
    let Some((test_db, db)) = database().await else {
        return;
    };

    opt_out(&db, GUILD_A, MEMBER_A).await;

    for (guild, member) in [
        (GUILD_A, MEMBER_A),
        (GUILD_A, MEMBER_B),
        (GUILD_B, MEMBER_A),
        (GUILD_B, MEMBER_B),
    ] {
        let (inserted, _) = record_event(
            &db,
            &event(guild, member, "first_message", "2026-10-12T00:00:00Z"),
        )
        .await
        .unwrap();
        assert_eq!(
            inserted,
            !(guild == GUILD_A && member == MEMBER_A),
            "suppression must drop only the matching pair"
        );
    }

    assert_eq!(event_count(&db, GUILD_A, MEMBER_A).await, 0);
    assert_eq!(event_count(&db, GUILD_A, MEMBER_B).await, 1);
    assert_eq!(event_count(&db, GUILD_B, MEMBER_A).await, 1);
    assert_eq!(event_count(&db, GUILD_B, MEMBER_B).await, 1);
    assert_eq!(member_row_count(&db, GUILD_A, MEMBER_A).await, 0);
    assert_eq!(member_row_count(&db, GUILD_A, MEMBER_B).await, 1);
    assert_eq!(member_row_count(&db, GUILD_B, MEMBER_A).await, 1);

    db.close().await;
    test_db.close().await.unwrap();
}

/// Opt-out purges the member's pre-existing event-store rows in the opting
/// guild only; the other member and the other guild survive byte-equivalent.
#[tokio::test]
async fn opt_out_purges_preexisting_member_rows_and_leaves_others() {
    let Some((test_db, db)) = database().await else {
        return;
    };

    for (i, (guild, member)) in [
        (GUILD_A, MEMBER_A),
        (GUILD_A, MEMBER_B),
        (GUILD_B, MEMBER_A),
        (GUILD_B, MEMBER_B),
    ]
    .iter()
    .enumerate()
    {
        record_event(
            &db,
            &event(
                guild,
                member,
                "first_message",
                &format!("2026-10-1{i}T00:00:00Z"),
            ),
        )
        .await
        .unwrap();
    }
    assert_eq!(guild_event_count(&db, GUILD_A).await, 2);

    opt_out(&db, GUILD_A, MEMBER_A).await;
    let purged: u64 = sqlx::query("DELETE FROM events WHERE guild_id = $1 AND member_id = $2")
        .bind(GUILD_A)
        .bind(MEMBER_A)
        .execute(db.pool())
        .await
        .unwrap()
        .rows_affected();
    assert_eq!(purged, 1);
    sqlx::query("DELETE FROM members WHERE guild_id = $1 AND member_id = $2")
        .bind(GUILD_A)
        .bind(MEMBER_A)
        .execute(db.pool())
        .await
        .unwrap();
    sqlx::query("INSERT INTO privacy_opt_out_audit (guild_id, member_id) VALUES ($1, $2)")
        .bind(GUILD_A)
        .bind(MEMBER_A)
        .execute(db.pool())
        .await
        .expect("one audit row per opt-out/purge");

    assert_eq!(event_count(&db, GUILD_A, MEMBER_A).await, 0);
    assert_eq!(member_row_count(&db, GUILD_A, MEMBER_A).await, 0);
    assert_eq!(event_count(&db, GUILD_A, MEMBER_B).await, 1);
    assert_eq!(event_count(&db, GUILD_B, MEMBER_A).await, 1);
    assert_eq!(event_count(&db, GUILD_B, MEMBER_B).await, 1);
    assert_eq!(guild_event_count(&db, GUILD_A).await, 1);
    assert_eq!(guild_event_count(&db, GUILD_B).await, 2);

    db.close().await;
    test_db.close().await.unwrap();
}

/// A disabled analytics category must drop ingestion for that guild while an
/// enabled category in the same guild still persists. Guild B (all enabled)
/// proves the toggle is guild-scoped.
#[tokio::test]
async fn disabled_analytics_category_drops_ingestion_while_enabled_category_persists() {
    let Some((test_db, db)) = database().await else {
        return;
    };

    sqlx::query(
        "INSERT INTO guild_analytics_settings (guild_id, presence_enabled, activity_enabled, voice_enabled) \
         VALUES ($1, false, true, false)",
    )
    .bind(GUILD_A)
    .execute(db.pool())
    .await
    .expect("per-guild analytics settings table must exist");
    sqlx::query(
        "INSERT INTO guild_analytics_settings (guild_id, presence_enabled, activity_enabled, voice_enabled) \
         VALUES ($1, true, true, true)",
    )
    .bind(GUILD_B)
    .execute(db.pool())
    .await
    .unwrap();

    for (event_type, at) in [
        ("presence_update", "2026-10-12T00:00:00Z"),
        ("first_message", "2026-10-12T00:01:00Z"),
        ("voice_session_start", "2026-10-12T00:02:00Z"),
    ] {
        record_event(&db, &event(GUILD_A, MEMBER_A, event_type, at))
            .await
            .unwrap();
        record_event(&db, &event(GUILD_B, MEMBER_A, event_type, at))
            .await
            .unwrap();
    }

    let guild_a: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE guild_id = $1 AND member_id = $2")
            .bind(GUILD_A)
            .bind(MEMBER_A)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(
        guild_a, 1,
        "only the enabled activity category may persist in guild A"
    );
    let activity: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE guild_id = $1 AND member_id = $2 AND event_type = 'first_message'",
    )
    .bind(GUILD_A)
    .bind(MEMBER_A)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(activity, 1);
    let guild_b: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE guild_id = $1 AND member_id = $2")
            .bind(GUILD_B)
            .bind(MEMBER_A)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(guild_b, 3, "guild B has every category enabled");

    db.close().await;
    test_db.close().await.unwrap();
}

/// Purge + suppression + audit must be transactionally safe: if the audit
/// receipt fails, the deletions and the suppression row roll back together.
#[tokio::test]
async fn audit_failure_rolls_back_purge_and_suppression() {
    let Some((test_db, db)) = database().await else {
        return;
    };

    record_event(
        &db,
        &event(GUILD_A, MEMBER_A, "first_message", "2026-10-12T00:00:00Z"),
    )
    .await
    .unwrap();
    assert_eq!(event_count(&db, GUILD_A, MEMBER_A).await, 1);

    sqlx::raw_sql(
        "CREATE FUNCTION reject_privacy_opt_out_receipt() RETURNS trigger AS $$ BEGIN
        RAISE EXCEPTION 'fixture receipt unavailable'; END $$ LANGUAGE plpgsql;
        CREATE TRIGGER reject_privacy_opt_out_receipt BEFORE INSERT ON privacy_opt_out_audit
        FOR EACH ROW EXECUTE FUNCTION reject_privacy_opt_out_receipt();",
    )
    .execute(db.pool())
    .await
    .expect("audit table must exist to attach the failure probe");

    let attempt: Result<(), sqlx::Error> = async {
        let mut tx = db.pool().begin().await?;
        sqlx::query("DELETE FROM events WHERE guild_id = $1 AND member_id = $2")
            .bind(GUILD_A)
            .bind(MEMBER_A)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO privacy_opt_outs (guild_id, member_id) VALUES ($1, $2)")
            .bind(GUILD_A)
            .bind(MEMBER_A)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO privacy_opt_out_audit (guild_id, member_id) VALUES ($1, $2)")
            .bind(GUILD_A)
            .bind(MEMBER_A)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
    .await;
    assert!(
        attempt.is_err(),
        "audit failure must abort the opt-out transaction"
    );

    assert_eq!(
        event_count(&db, GUILD_A, MEMBER_A).await,
        1,
        "purge must roll back when the receipt fails"
    );
    let suppression: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM privacy_opt_outs WHERE guild_id = $1 AND member_id = $2",
    )
    .bind(GUILD_A)
    .bind(MEMBER_A)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(suppression, 0);

    db.close().await;
    test_db.close().await.unwrap();
}

#[tokio::test]
async fn support_hide_is_dry_by_default_and_leaves_the_members_own_choice() {
    let Some((fixture, db)) = database().await else {
        return;
    };
    let base_url = std::env::var("TWO_TEST_DATABASE_URL").expect("checked by database()");
    let (head, _) = base_url.rsplit_once('/').expect("database URL has a path");
    let url = format!("{head}/{}", fixture.name());
    let cli = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_leaderboard-support-hide"))
            .env_clear()
            .env("TWO_DATABASE_URL", &url)
            .env("TWO_DATABASE_TLS", "local-only")
            .env("GUILD_ID", GUILD_A)
            .args(args)
            .output()
            .expect("run support hide")
    };
    let sources = async || -> Vec<String> {
        sqlx::query_scalar("SELECT source FROM leaderboard_hides ORDER BY source")
            .fetch_all(db.pool())
            .await
            .expect("hides")
    };
    sqlx::query("INSERT INTO leaderboard_hides (guild_id, member_id) VALUES ($1, $2)")
        .bind(GUILD_A)
        .bind(MEMBER_A)
        .execute(db.pool())
        .await
        .expect("the member's own choice");

    for refused in [
        &[
            "--guild", GUILD_B, "--member", MEMBER_A, "--hide", "--apply",
        ][..],
        &[
            "--guild", GUILD_A, "--member", MEMBER_A, "--hide", "--clear", "--apply",
        ],
        &["--guild", GUILD_A, "--member", MEMBER_A, "--apply"],
        &["--guild", GUILD_A, "--hide", "--apply"],
        &[
            "--guild",
            GUILD_A,
            "--member",
            MEMBER_A,
            "--confirm-coverage",
            "--apply",
        ],
        &["--guild", GUILD_B, "--confirm-coverage", "--apply"],
        &[
            "--guild",
            two_bot_cutover::LIVE_GUILD_ID,
            "--member",
            MEMBER_A,
            "--hide",
            "--apply",
        ],
    ] {
        assert_eq!(cli(refused).status.code(), Some(2), "{refused:?}");
    }
    let dry = cli(&["--guild", GUILD_A, "--member", MEMBER_A, "--hide"]);
    assert!(dry.status.success());
    let dry = String::from_utf8_lossy(&dry.stdout).into_owned();
    for line in [
        "support hide: off",
        "discord hide: on",
        "analytics opt-out: off",
    ] {
        assert!(dry.contains(line), "{dry}");
    }
    assert_eq!(sources().await, ["discord"]);

    for _ in 0..2 {
        assert!(
            cli(&["--guild", GUILD_A, "--member", MEMBER_A, "--hide", "--apply"])
                .status
                .success()
        );
        assert_eq!(sources().await, ["discord", "support"]);
    }
    assert!(
        cli(&["--guild", GUILD_A, "--member", MEMBER_A, "--clear", "--apply"])
            .status
            .success()
    );
    assert_eq!(sources().await, ["discord"]);

    let confirmed = async || -> bool {
        support_coverage(db.pool(), GUILD_A.parse().expect("guild"))
            .await
            .expect("coverage")
            .1
    };
    for (args, after, line) in [
        (&["--confirm-coverage"][..], false, "not proof"),
        (
            &["--confirm-coverage", "--apply"],
            true,
            "coverage: confirmed",
        ),
        (&["--withdraw-coverage"], true, "coverage: confirmed"),
        (
            &["--withdraw-coverage", "--apply"],
            false,
            "coverage: not confirmed",
        ),
    ] {
        let output = cli(&[&["--guild", GUILD_A], args].concat());
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && text.contains(line), "{text}");
        assert!(text.contains("support hides on record: 0"), "{text}");
        assert_eq!(confirmed().await, after, "{args:?}");
        assert_eq!(sources().await, ["discord"], "no hide changes");
    }
    db.close().await;
    fixture.close().await.expect("drop disposable database");
}

/// Runs the statements of the releases before 0511, also while nobody hides and
/// after their view is lost. Those releases do not know the website's hides, so no
/// ranking may answer. Their `/privacy` reaches the member's Discord choice only.
/// The test login is a superuser, which row security would not bind.
#[tokio::test]
async fn an_older_release_cannot_rank_members_and_changes_only_the_discord_hide() {
    let Some((fixture, db)) = database().await else {
        return;
    };
    let (guild, member) = (GUILD_A.parse().unwrap(), MEMBER_A.parse().unwrap());
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO member_levels (guild_id, member_id, xp, message_xp, updated_at)
         VALUES ('{GUILD_A}', '{MEMBER_A}', 5, 5, now());
         INSERT INTO member_season_xp (guild_id, member_id, season_id, seasonal_xp, updated_at)
         VALUES ('{GUILD_A}', '{MEMBER_A}', 's', 5, now());"
    )))
    .execute(db.pool())
    .await
    .expect("seed rankings");
    let older = async |statement: &'static str| {
        sqlx::query(statement)
            .bind(GUILD_A)
            .bind(MEMBER_A)
            .fetch_all(db.pool())
            .await
            .map(|rows| rows.len())
    };
    let boards_refuse = async |state: &str| {
        for statement in [
            "SELECT l.member_id FROM member_levels l WHERE l.guild_id = $1 AND $2 <> ''
               AND NOT EXISTS (SELECT FROM member_leaderboard_opt_outs o
                               WHERE o.guild_id = $1 AND o.member_id = l.member_id)",
            "SELECT xp.member_id FROM member_season_xp xp WHERE xp.guild_id = $1 AND $2 <> ''
               AND NOT EXISTS (SELECT FROM member_leaderboard_opt_outs o
                               WHERE o.guild_id = $1 AND o.member_id = xp.member_id)",
            "SELECT count(*) FROM member_levels l WHERE l.guild_id = $1
               AND NOT EXISTS (SELECT FROM member_leaderboard_opt_outs
                               WHERE guild_id = $1 AND member_id = $2)",
        ] {
            let answer = older(statement).await;
            assert!(answer.is_err(), "{state}: {answer:?} from {statement}");
        }
    };
    let hidden = async || {
        let mut held = Vec::new();
        for source in [HideSource::Discord, HideSource::Web, HideSource::Support] {
            held.push(
                leaderboard_opted_out(db.pool(), guild, member, source)
                    .await
                    .expect("hide"),
            );
        }
        held
    };
    boards_refuse("nobody hides").await;

    for source in [HideSource::Web, HideSource::Support] {
        set_leaderboard_opt_out(db.pool(), guild, member, source, true)
            .await
            .expect("hide");
    }
    older("INSERT INTO member_leaderboard_opt_outs (guild_id, member_id) VALUES ($1, $2) ON CONFLICT DO NOTHING")
        .await
        .expect("an older /privacy saves the Discord hide");
    assert_eq!(hidden().await, [true, true, true]);
    boards_refuse("every source hides").await;
    older("DELETE FROM member_leaderboard_opt_outs WHERE guild_id = $1 AND member_id = $2")
        .await
        .expect("an older /privacy clears the Discord hide");
    assert_eq!(hidden().await, [false, true, true]);

    sqlx::raw_sql("DROP VIEW member_leaderboard_opt_outs")
        .execute(db.pool())
        .await
        .expect("lose the view");
    boards_refuse("the view is lost").await;
    db.close().await;
    fixture.close().await.expect("drop disposable database");
}
