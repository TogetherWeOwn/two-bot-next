//! Age expiry of `community_facts`. Ages are relative to the database clock, so
//! the cohorts do not drift as the published cutover moves into the past.

use sqlx::PgPool;
use time::{format_description::well_known::Rfc3339, OffsetDateTime};
use two_bot_core::community_store::{mark_stream_coverage, run_closed_week, ScorecardLoad};
use two_bot_core::rsvp_store::{record_checkin, CheckinWrite};
use two_bot_core::{previous_closed_week, AttendanceProof, COMMUNITY_FACT_TYPES};
use two_bot_cutover::retention::{
    handle_guild_delete, request_user_deletion, run_retention_with_cutover, RetentionMode,
    RetentionReport, V12Cutover,
};
use two_bot_testsupport::TestDatabase;

const GUILD: &str = "111111111111111111";
const GONE_GUILD: &str = "333333333333333333";
const MEMBER: &str = "444444444444444444";
const OTHER_MEMBER: &str = "555555555555555555";
const CHECKIN: &str = "event_attended";
const RAW: [&str; 5] = [
    "message_created",
    "voice_session_started",
    "voice_session_ended",
    "member_joined",
    "rules_accepted",
];

async fn database() -> Option<TestDatabase> {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert_ne!(
            std::env::var("GITHUB_ACTIONS").as_deref(),
            Ok("true"),
            "CI must configure the community facts retention suite"
        );
        eprintln!("SKIP community facts retention: TWO_TEST_DATABASE_URL not set");
        return None;
    };
    let migrations = sqlx::migrate!("./migrations");
    Some(TestDatabase::create(&url, &migrations).await.unwrap())
}

/// Store one fact that happened `age` (a PostgreSQL interval) ago, in the writers' format.
async fn fact(pool: &PgPool, guild: &str, member: &str, event_type: &str, age: &str) {
    sqlx::query(
        r#"INSERT INTO community_facts
             (guild_id, event_type, source_event_id, actor_id, occurred_at, source,
              classifier_version, classification, matched_rule, idempotency_key)
           SELECT $1, $3, key, $2,
                  to_char(now() AT TIME ZONE 'UTC' - $4::interval, 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
                  'fixture', 'v1', 'eligible_human', 'fixture', key
           FROM concat_ws('/', $1::text, $2::text, $3::text, $4::text) AS key"#,
    )
    .bind(guild)
    .bind(member)
    .bind(event_type)
    .bind(age)
    .execute(pool)
    .await
    .unwrap();
}

/// v12 took effect this many days ago. `None` is a database where it has not.
fn v12(days_ago: Option<i64>) -> V12Cutover {
    let at = days_ago.map(|days| OffsetDateTime::now_utc() - time::Duration::days(days));
    V12Cutover::from_setting(at.map(|at| at.format(&Rfc3339).unwrap()).as_deref())
}

async fn run(pool: &PgPool, mode: RetentionMode, cutover: V12Cutover) -> RetentionReport {
    let gone = |guilds: &[String]| guilds.iter().cloned().collect();
    run_retention_with_cutover(pool, mode, cutover, gone)
        .await
        .unwrap()
}

async fn facts(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar("SELECT to_jsonb(f)::text FROM community_facts AS f ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn each_class_expires_at_its_published_age() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    // (v12 took effect, class, kept age, expired age)
    let raw = |cutover, kept, expired| RAW.map(|class| (cutover, class, kept, expired));
    let mut cases = Vec::new();
    // Before v12: 30 days for raw captures, 90 for attendance.
    cases.extend(raw(None, "29 days 23 hours", "30 days 1 hour"));
    cases.push((None, CHECKIN, "89 days 23 hours", "90 days 1 hour"));
    // Collected under v12: 13 and 25 calendar months.
    let long_ago = Some(1000);
    cases.extend(raw(long_ago, "13 months -1 hours", "13 months 1 hour"));
    cases.push((long_ago, CHECKIN, "25 months -1 hours", "25 months 1 hour"));
    // One hour either side of v12: only the row from before it has the shorter limit.
    cases.extend(raw(Some(35), "34 days 23 hours", "35 days 1 hour"));
    cases.push((Some(95), CHECKIN, "94 days 23 hours", "95 days 1 hour"));
    // Both rows are from before v12, so the shorter limit still decides.
    cases.extend(raw(Some(10), "29 days 23 hours", "30 days 1 hour"));
    cases.push((Some(10), CHECKIN, "89 days 23 hours", "90 days 1 hour"));

    for cutover in [None, long_ago, Some(35), Some(95), Some(10)] {
        sqlx::query("TRUNCATE community_facts")
            .execute(pool)
            .await
            .unwrap();
        let group: Vec<_> = cases.iter().filter(|case| case.0 == cutover).collect();
        for (_, class, kept, _) in &group {
            fact(pool, GUILD, MEMBER, class, kept).await;
        }
        let kept = facts(pool).await;
        for (_, class, _, expired) in &group {
            fact(pool, GUILD, MEMBER, class, expired).await;
        }
        let all = facts(pool).await;
        let expired = group.len() as u64;

        let preview = run(pool, RetentionMode::DryRun, v12(cutover)).await;
        assert_eq!(preview.community_facts_expired, expired, "{cutover:?}");
        assert_eq!(facts(pool).await, all, "a dry run writes nothing");

        let swept = run(pool, RetentionMode::Execute, v12(cutover)).await;
        assert_eq!(swept.community_facts_expired, expired, "{cutover:?}");
        assert_eq!(swept.total_deleted(), expired, "no other class counts them");
        assert_eq!(facts(pool).await, kept, "{cutover:?}");

        let again = run(pool, RetentionMode::Execute, v12(cutover)).await;
        assert_eq!(again.community_facts_expired, 0);
        assert_eq!(facts(pool).await, kept, "{cutover:?}");
    }
    db.close().await.unwrap();
}

/// A time that cannot be read must not stop the run that completes member deletions.
#[tokio::test]
async fn an_unreadable_time_does_not_stop_the_run() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    fact(pool, GUILD, MEMBER, "member_joined", "40 days").await;
    sqlx::query("UPDATE community_facts SET occurred_at = 'garbage'")
        .execute(pool)
        .await
        .unwrap();
    fact(pool, GUILD, MEMBER, "message_created", "40 days").await;
    for cutover in [None, Some(1)] {
        let preview = run(pool, RetentionMode::DryRun, v12(cutover)).await;
        assert_eq!(preview.community_facts_expired, 1);
    }
    let swept = run(pool, RetentionMode::Execute, v12(Some(1))).await;
    assert_eq!(swept.community_facts_expired, 1);
    assert_eq!(facts(pool).await.len(), 1);
    db.close().await.unwrap();
}

/// The shortest window is 30 days, so the last closed week scores the same after a sweep.
#[tokio::test]
async fn a_sweep_leaves_the_weekly_scorecard_unchanged() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let now = OffsetDateTime::now_utc();
    let (week_start, week_end) = previous_closed_week(now.unix_timestamp() * 1000);
    let start = OffsetDateTime::parse(&week_start, &Rfc3339).unwrap();
    for class in COMMUNITY_FACT_TYPES {
        mark_stream_coverage(pool, GUILD, class, &week_start, &week_end, &week_end)
            .await
            .unwrap();
        fact(pool, GUILD, MEMBER, class, "800 days").await;
        let age = (now - start).whole_seconds() - 3600;
        fact(pool, GUILD, MEMBER, class, &format!("{age} seconds")).await;
    }
    let score = async || {
        sqlx::query("TRUNCATE community_scorecard_runs")
            .execute(pool)
            .await
            .unwrap();
        let load = ScorecardLoad {
            guild_id: GUILD.to_owned(),
            classifier_version: "v1".to_owned(),
            week_start: week_start.clone(),
            week_end: week_end.clone(),
            watermark: 0,
            generated_at: week_end.clone(),
            recommendations_enabled: false,
            correction_cycles: 0,
        };
        run_closed_week(pool, load).await.unwrap().0
    };
    let before = score().await;
    assert!(before.contains(r#""coverageState":"complete""#), "{before}");
    assert!(before.contains(r#""weeklyActiveHumans":1"#), "{before}");
    let report = run(pool, RetentionMode::Execute, v12(None)).await;
    assert_eq!(report.community_facts_expired, 6);
    assert_eq!(score().await, before);
    db.close().await.unwrap();
}

/// Age expiry runs before member deletion and guild purge. The dry run must count each
/// fact in the stage that removes it, and both of those promises must still be kept.
#[tokio::test]
async fn expiry_keeps_deletion_guild_purge_and_opt_out_promises() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    for cutover in [None, Some(10)] {
        for guild in [GUILD, GONE_GUILD] {
            for member in [MEMBER, OTHER_MEMBER] {
                fact(pool, guild, member, "message_created", "1 day").await;
                fact(pool, guild, member, "message_created", "40 days").await;
                fact(pool, guild, member, CHECKIN, "40 days").await;
            }
            request_user_deletion(pool, guild, MEMBER).await.unwrap();
        }
        assert!(handle_guild_delete(pool, GONE_GUILD, None).await.unwrap());

        let counts = |report: RetentionReport| {
            (
                report.community_facts_expired,
                report.guild_rows_purged,
                report.deletions_completed,
                report.total_deleted(),
            )
        };
        let preview = counts(run(pool, RetentionMode::DryRun, v12(cutover)).await);
        let swept = counts(run(pool, RetentionMode::Execute, v12(cutover)).await);
        assert_eq!(preview, swept, "{cutover:?}");
        assert_eq!((swept.0, swept.2), (4, 2), "{cutover:?}");
        let left: Vec<(String, String)> =
            sqlx::query_as("SELECT guild_id, actor_id FROM community_facts")
                .fetch_all(pool)
                .await
                .unwrap();
        let other = (GUILD.to_owned(), OTHER_MEMBER.to_owned());
        assert_eq!(left, [other.clone(), other], "{cutover:?}");
        sqlx::query("TRUNCATE community_facts")
            .execute(pool)
            .await
            .unwrap();
    }

    sqlx::query("INSERT INTO privacy_opt_outs (guild_id, member_id) VALUES ($1, $2)")
        .bind(GUILD)
        .bind(MEMBER)
        .execute(pool)
        .await
        .unwrap();
    run(pool, RetentionMode::Execute, v12(None)).await;
    let checkin = CheckinWrite {
        guild_id: GUILD.to_owned(),
        event_occurrence_id: "event".to_owned(),
        member_id: MEMBER.to_owned(),
        occurred_at: "2026-12-20T00:00:00.000Z".to_owned(),
        proof: AttendanceProof::HostCheckin,
        classifier_version: "v1".to_owned(),
        classification: "eligible_human".to_owned(),
        matched_rule: "fixture".to_owned(),
    };
    assert!(!record_checkin(pool, &checkin).await.unwrap());
    assert!(facts(pool).await.is_empty());
    db.close().await.unwrap();
}
