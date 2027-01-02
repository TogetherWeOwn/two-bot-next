//! Inactivity sweep sqlx store (TOG-10092).
//!
//! Ports the `flagInactive()` write path from legacy `src/jobs/inactivity.ts`
//! onto the funnel `events`/`members` tables (0001, S6-owned): select the
//! quiet members, record one `member_inactive` event each, project
//! `inactive_flagged_at`. The pure selection stays in [`crate::inactivity`]:
//! this module only moves rows, so the SQL is a thin transliteration of the
//! legacy query.
//!
//! Behind the `db` feature so domain unit tests never need a Postgres driver.
//! The hourly scheduler uses [`GuildSweep`] to resume bounded passes. Nothing
//! here messages anybody (read-only contract, see
//! [`crate::inactivity`]).
//!
//! Legacy table/column names are kept exactly. Timestamps bind as ISO-8601
//! UTC with `::timestamptz` casts (repo convention from 0001/0002).

use std::collections::HashSet;
use std::time::Instant;

use sqlx::{Pool, Postgres};

use super::inactivity::{
    flag_inactive, should_flag, InactivityCandidate, InactivityOutcome, INACTIVITY_EVENT_SOURCE,
};

/// Inactivity store failure: transport, or a sweep timestamp that never parsed.
#[derive(Debug, thiserror::Error)]
pub enum InactivityStoreError {
    #[error("inactivity store database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("invalid inactivity sweep timestamp: {0:?}")]
    InvalidTimestamp(String),
    #[error("invalid inactivity sweep budget: {0:?}")]
    InvalidBudget(String),
}

/// Quiet-member rows per select: the sweep re-runs the bounded select until
/// it comes back empty, so no single read materializes an unbounded row set.
const SWEEP_PAGE_ROWS: usize = 4_096;

/// Page/time budget for one [`GuildSweep::run_pass`]: at most `max_pages`
/// keyset selects, stopping early when `deadline` passes.
/// Large memberships complete across passes.
#[derive(Debug, Clone, Copy)]
pub struct SweepBudget {
    /// Maximum keyset selects this pass reads. Zero is rejected with
    /// [`InactivityStoreError::InvalidBudget`] before any select: a zero
    /// budget that returned "more work" with an unchanged cursor would spin
    /// a resume loop forever, and silently reading a page anyway would write
    /// events after the budget was exhausted.
    pub max_pages: usize,
    /// Wall-clock budget checked before each select and member transaction.
    pub deadline: Instant,
}

/// Opaque resume position for a budgeted sweep, carried from one
/// [`GuildSweep::run_pass`] to the next. Callers never inspect it: the
/// keyset cursor inside keeps pages disjoint across passes, and the pinned
/// sweep time keeps the cutoff and outcome stamps fixed, so the union across
/// passes is byte-identical to one complete sweep at the originating time no
/// matter what `now`/`days` later passes are called with.
#[derive(Debug, Clone)]
pub struct SweepCursor {
    cursor: Option<(String, String)>,
    /// Sweep time pinned by the originating pass: resume passes reuse it
    /// instead of their own `now`/`days`, so a member that goes quiet between
    /// passes is never silently skipped behind the cursor.
    now_ms: i64,
    /// Day threshold pinned beside `now_ms`.
    days: u64,
}

impl SweepCursor {
    fn new(now: &str, days: u64) -> Result<Self, InactivityStoreError> {
        let now_ms = super::funnel::parse_iso_millis(now)
            .ok_or_else(|| InactivityStoreError::InvalidTimestamp(now.to_owned()))?;
        Ok(Self {
            cursor: None,
            now_ms,
            days,
        })
    }
}

/// One configured guild's sweep, owned by the scheduler across hourly passes.
/// Drop it after completion to start a new cutoff and cursor on the next tick.
pub struct GuildSweep {
    guild: String,
    progress: SweepCursor,
}

impl GuildSweep {
    pub fn new(guild: &str, now_ms: i64, days: u64) -> Self {
        Self {
            guild: guild.to_owned(),
            progress: SweepCursor {
                cursor: None,
                now_ms,
                days,
            },
        }
    }

    pub fn days(&self) -> u64 {
        self.progress.days
    }

    /// Returns the pass outcome and whether the sweep completed. On failure
    /// or cancellation, `self` retains the last settled key and pinned time.
    pub async fn run_pass(
        &mut self,
        pool: &Pool<Postgres>,
        budget: SweepBudget,
    ) -> Result<(InactivityOutcome, bool), InactivityStoreError> {
        run_sweep_inner(pool, Some(&self.guild), &mut self.progress, Some(budget)).await
    }
}

/// SQL for the flag that covers a member's current quiet spell: their
/// `inactive_flagged_at`, or NULL when they have been seen since it was
/// decided. A member was last seen when they were last active or when they
/// joined, whichever is later, so a rejoin starts a new spell. A sweep only
/// flags members last seen before its cutoff, so anyone seen at or after that
/// cutoff has returned, even if the activity was saved late and is older than
/// the flag itself. The cutoff comes from the flag's own event, found by its
/// unique key, because the threshold can change later. Without a readable
/// event, only activity since the flag counts as a return.
macro_rules! current_flag {
    () => {
        r#"CASE WHEN GREATEST(last_active_at, joined_at) >= COALESCE(
                    (SELECT members.inactive_flagged_at - make_interval(hours => 24 *
                            substring(flag.metadata FROM '^[{]"thresholdDays":([0-9]{1,6})[}]$')::int)
                       FROM events AS flag
                      WHERE flag.idempotency_key = members.guild_id || ':' || members.member_id
                            || ':member_inactive:' || to_char(members.inactive_flagged_at
                                AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"')),
                    inactive_flagged_at)
                THEN NULL ELSE inactive_flagged_at END"#
    };
}

/// One hourly sweep (legacy `flagInactive`): select members still present,
/// not bots, quiet since before the cutoff, and not yet flagged for this quiet
/// spell; record one `member_inactive` event each and return their ids.
/// Each quiet spell is flagged once; legacy repeated the flag. `days` is the
/// `TWO_INACTIVITY_DAYS` threshold, `now` the sweep time as ISO-8601 UTC. An
/// unparseable `now` fails the sweep with
/// [`InactivityStoreError::InvalidTimestamp`] before any query or write.
pub async fn run_sweep(
    pool: &Pool<Postgres>,
    now: &str,
    days: u64,
) -> Result<InactivityOutcome, InactivityStoreError> {
    let mut progress = SweepCursor::new(now, days)?;
    let (outcome, _) = run_sweep_inner(pool, None, &mut progress, None).await?;
    Ok(outcome)
}

fn zero_page_budget() -> InactivityStoreError {
    InactivityStoreError::InvalidBudget("max_pages must be at least 1".to_owned())
}

async fn run_sweep_inner(
    pool: &Pool<Postgres>,
    guild: Option<&str>,
    progress: &mut SweepCursor,
    budget: Option<SweepBudget>,
) -> Result<(InactivityOutcome, bool), InactivityStoreError> {
    if budget.is_some_and(|budget| budget.max_pages == 0) {
        return Err(zero_page_budget());
    }
    let (now_ms, days) = (progress.now_ms, progress.days);
    let cutoff_ms = super::inactivity::inactivity_cutoff_ms(now_ms, days);
    let cutoff = super::funnel::format_iso_millis(cutoff_ms);
    /// One sweep row: guild, member, last-seen, bot flag.
    /// Timestamps decode as `OffsetDateTime` and format in Rust (the
    /// `rsvp_store` `iso_millis` pattern): no `to_char` quoting in SQL.
    type SweepRow = (
        String,
        String,
        Option<sqlx::types::time::OffsetDateTime>,
        bool,
    );
    /// `OffsetDateTime` to epoch millis for the shared ISO formatter.
    fn epoch_millis(dt: &sqlx::types::time::OffsetDateTime) -> i64 {
        dt.unix_timestamp() * 1000 + i64::from(dt.millisecond())
    }
    let mut written: Vec<(String, String)> = Vec::with_capacity(SWEEP_PAGE_ROWS);
    let mut outcome = InactivityOutcome { flagged: vec![] };
    let deadline_reached = || budget.is_some_and(|budget| Instant::now() >= budget.deadline);
    macro_rules! select_members {
        ($guild_filter:literal) => {
            concat!(
                "SELECT guild_id, member_id, GREATEST(last_active_at, joined_at), is_bot
               FROM members
              WHERE left_at IS NULL
                AND NOT is_bot
                AND GREATEST(last_active_at, joined_at) < $1::timestamptz
                AND ",
                current_flag!(),
                " IS NULL
                AND NOT EXISTS (
                    SELECT 1 FROM privacy_opt_outs AS opt
                    WHERE opt.guild_id = members.guild_id
                      AND opt.member_id = members.member_id
                )
                AND (NOT $3::boolean OR (guild_id, member_id) > ($4, $5))",
                $guild_filter,
                "
              ORDER BY guild_id, member_id
              LIMIT $2",
            )
        };
    }
    let select = if guild.is_some() {
        select_members!(" AND guild_id = $6")
    } else {
        select_members!("")
    };
    let mut pages = 0;
    let completed = 'scan: loop {
        if budget.is_some_and(|budget| pages >= budget.max_pages) || deadline_reached() {
            break false;
        }
        let (has_cursor, cursor_guild, cursor_member) = progress
            .cursor
            .as_ref()
            .map(|(guild_id, member_id)| (true, guild_id.as_str(), member_id.as_str()))
            .unwrap_or((false, "", ""));
        let query = sqlx::query_as(select)
            .bind(&cutoff)
            .bind(SWEEP_PAGE_ROWS as i64)
            .bind(has_cursor)
            .bind(cursor_guild)
            .bind(cursor_member);
        let query = if let Some(guild) = guild {
            query.bind(guild)
        } else {
            query
        };
        let rows: Vec<SweepRow> = query.fetch_all(pool).await?;
        pages += 1;
        if rows.is_empty() {
            break true;
        }
        let page_len = rows.len();
        let page_end = rows
            .last()
            .map(|(guild_id, member_id, _, _)| (guild_id.clone(), member_id.clone()));
        let candidates: Vec<InactivityCandidate> = rows
            .into_iter()
            .map(
                |(guild_id, member_id, last_seen, is_bot)| InactivityCandidate {
                    guild_id,
                    member_id,
                    last_seen_ms: last_seen.as_ref().map(epoch_millis),
                    flagged_at_ms: None,
                    is_bot,
                    has_left: false,
                },
            )
            .collect();
        let page = flag_inactive(&candidates, now_ms, days);
        let page_start = outcome.flagged.len();
        outcome.flagged.extend(page.flagged);
        let mut previous_key = None;
        for flagged in &outcome.flagged[page_start..] {
            if let Some(key) = previous_key.take() {
                progress.cursor = Some(key);
            }
            if deadline_reached() {
                break 'scan false;
            }
            previous_key = Some((flagged.guild_id.clone(), flagged.member_id.clone()));
            let key = super::inactivity::member_inactive_event_key(
                &flagged.guild_id,
                &flagged.member_id,
                &flagged.occurred_at,
            );
            let mut tx = pool.begin().await?;
            sqlx::query("LOCK TABLE events, members, privacy_opt_outs IN ROW EXCLUSIVE MODE")
                .execute(&mut *tx)
                .await?;
            type FreshRow = (
                Option<sqlx::types::time::OffsetDateTime>,
                Option<sqlx::types::time::OffsetDateTime>,
                bool,
                Option<sqlx::types::time::OffsetDateTime>,
            );
            let fresh: Option<FreshRow> = sqlx::query_as(concat!(
                "SELECT GREATEST(last_active_at, joined_at), ",
                current_flag!(),
                ", is_bot, left_at
               FROM members WHERE guild_id = $1 AND member_id = $2 FOR UPDATE",
            ))
            .bind(&flagged.guild_id)
            .bind(&flagged.member_id)
            .fetch_optional(&mut *tx)
            .await?;
            let Some((last_seen, flagged_at, is_bot, left_at)) = fresh else {
                tx.rollback().await?;
                continue;
            };
            let current = InactivityCandidate {
                guild_id: flagged.guild_id.clone(),
                member_id: flagged.member_id.clone(),
                last_seen_ms: last_seen.as_ref().map(epoch_millis),
                flagged_at_ms: flagged_at.as_ref().map(epoch_millis),
                is_bot,
                has_left: left_at.is_some(),
            };
            if current.flagged_at_ms.is_some() || !should_flag(&current, cutoff_ms) {
                tx.rollback().await?;
                continue;
            }
            if crate::privacy::suppressed_in(&mut tx, &flagged.guild_id, &flagged.member_id).await?
            {
                tx.rollback().await?;
                continue;
            }
            let inserted: Option<(i64,)> = sqlx::query_as(
            "INSERT INTO events (event_type, member_id, guild_id, occurred_at, source, metadata, idempotency_key)
             VALUES ('member_inactive', $1, $2, $3::timestamptz, $4, $5, $6)
             ON CONFLICT (idempotency_key) DO NOTHING RETURNING id",
        )
        .bind(&flagged.member_id)
        .bind(&flagged.guild_id)
        .bind(&flagged.occurred_at)
        .bind(INACTIVITY_EVENT_SOURCE)
        .bind(format!("{{\"thresholdDays\":{days}}}"))
        .bind(&key)
        .fetch_optional(&mut *tx)
        .await?;
            if inserted.is_some() {
                sqlx::query(
                    "UPDATE members SET inactive_flagged_at = $1::timestamptz
                  WHERE guild_id = $2 AND member_id = $3",
                )
                .bind(&flagged.occurred_at)
                .bind(&flagged.guild_id)
                .bind(&flagged.member_id)
                .execute(&mut *tx)
                .await?;
                written.push((flagged.guild_id.clone(), flagged.member_id.clone()));
            } else if sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM events WHERE idempotency_key = $1",
            )
            .bind(&key)
            .fetch_one(&mut *tx)
            .await?
                > 0
            {
                written.push((flagged.guild_id.clone(), flagged.member_id.clone()));
            }
            tx.commit().await?;
        }
        progress.cursor = page_end;
        if page_len < SWEEP_PAGE_ROWS {
            break true;
        }
    };
    let written_set: HashSet<(&str, &str)> = written
        .iter()
        .map(|(guild_id, member_id)| (guild_id.as_str(), member_id.as_str()))
        .collect();
    outcome
        .flagged
        .retain(|f| written_set.contains(&(f.guild_id.as_str(), f.member_id.as_str())));
    Ok((outcome, completed))
}

#[cfg(test)]
mod tests {
    use crate::database_tls::{connect_options, TlsPolicy};
    use sqlx::postgres::PgPoolOptions;

    use super::*;

    /// Only an absent URL skips the test. Configured setup failures are errors.
    async fn test_pool(prefix: &str) -> Result<Option<(Pool<Postgres>, String)>, sqlx::Error> {
        let url = match std::env::var("TWO_TEST_DATABASE_URL") {
            Ok(url) => url,
            Err(std::env::VarError::NotPresent) => return Ok(None),
            Err(_) => panic!("TWO_TEST_DATABASE_URL must be Unicode"),
        };
        test_pool_with_url(prefix, &url).await.map(Some)
    }

    async fn test_pool_with_url(
        prefix: &str,
        url: &str,
    ) -> Result<(Pool<Postgres>, String), sqlx::Error> {
        let options = connect_options(url, TlsPolicy::LocalOnly)
            .map_err(|msg| sqlx::Error::InvalidArgument(msg.to_owned()))?;
        let host = options.get_host();
        assert!(
            host == "agent-testdb"
                || (host == "localhost"
                    && std::env::var("GITHUB_ACTIONS").as_deref() == Ok("true")),
            "test-container-only URL"
        );
        assert_eq!(
            options.get_username(),
            "agent_test",
            "test-container-only user"
        );
        static NEXT_SCHEMA: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock")
            .as_nanos();
        let schema = format!(
            "{prefix}_{}_{nonce}_{}",
            std::process::id(),
            NEXT_SCHEMA.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        assert!(is_test_schema_name(&schema), "safe unique test schema");
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options.clone())
            .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        admin.close().await;
        let pool = PgPoolOptions::new()
            .max_connections(3)
            .connect_with(options.options([("search_path", schema.as_str())]))
            .await?;
        sqlx::raw_sql(include_str!("../../cutover/migrations/0001_funnel.sql"))
            .execute(&pool)
            .await?;
        sqlx::raw_sql(
            "CREATE TABLE IF NOT EXISTS privacy_opt_outs (
               guild_id TEXT NOT NULL,
               member_id TEXT NOT NULL,
               opted_out_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
               PRIMARY KEY (guild_id, member_id)
             )",
        )
        .execute(&pool)
        .await?;
        Ok((pool, schema))
    }

    /// Test-only schema names: lowercase identifier characters, so DDL
    /// interpolation cannot break out of the identifier position.
    fn is_test_schema_name(schema: &str) -> bool {
        !schema.is_empty()
            && schema.len() <= 63
            && schema
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    }

    async fn drop_schema(pool: &Pool<Postgres>, schema: &str) {
        assert!(is_test_schema_name(schema));
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(pool)
            .await
            .expect("clean up owned test schema");
        pool.close().await;
    }

    async fn seed_member(
        pool: &Pool<Postgres>,
        member: &str,
        joined_at: &str,
        last_active_at: Option<&str>,
        is_bot: bool,
        left_at: Option<&str>,
    ) {
        sqlx::query(
            "INSERT INTO members (guild_id, member_id, joined_at, last_active_at, is_bot, left_at)
             VALUES ('guild-a', $1, $2::timestamptz, $3::timestamptz, $4, $5::timestamptz)",
        )
        .bind(member)
        .bind(joined_at)
        .bind(last_active_at)
        .bind(is_bot)
        .bind(left_at)
        .execute(pool)
        .await
        .expect("seed member");
    }

    #[tokio::test]
    async fn sweep_flags_quiet_members_once_and_never_messages() {
        let Some((pool, schema)) = test_pool("tog_10092_inactivity")
            .await
            .expect("test database setup")
        else {
            eprintln!("skipping inactivity_store test: TWO_TEST_DATABASE_URL not set");
            return;
        };
        seed_member(
            &pool,
            "quiet",
            "2026-07-01T00:00:00.000Z",
            None,
            false,
            None,
        )
        .await;
        seed_member(
            &pool,
            "active",
            "2026-07-01T00:00:00.000Z",
            Some("2026-09-06T00:00:00.000Z"),
            false,
            None,
        )
        .await;
        seed_member(&pool, "bot", "2026-07-01T00:00:00.000Z", None, true, None).await;
        seed_member(
            &pool,
            "left",
            "2026-07-01T00:00:00.000Z",
            None,
            false,
            Some("2026-08-01T00:00:00.000Z"),
        )
        .await;
        let first = run_sweep(&pool, "2026-09-07T00:00:00.000Z", 14)
            .await
            .expect("first sweep");
        assert_eq!(
            first
                .flagged
                .iter()
                .map(|f| f.member_id.as_str())
                .collect::<Vec<_>>(),
            ["quiet"]
        );
        let events: Vec<(String,)> = sqlx::query_as(
            "SELECT idempotency_key FROM events WHERE event_type = 'member_inactive'",
        )
        .fetch_all(&pool)
        .await
        .expect("event rows");
        assert_eq!(events.len(), 1);
        let flagged_at: (Option<String>,) = sqlx::query_as(
            "SELECT to_char(inactive_flagged_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')
               FROM members WHERE guild_id = 'guild-a' AND member_id = 'quiet'",
        )
        .fetch_one(&pool)
        .await
        .expect("flag timestamp");
        assert_eq!(flagged_at.0.as_deref(), Some("2026-09-07T00:00:00.000Z"));
        let second = run_sweep(&pool, "2026-09-07T01:00:00.000Z", 14)
            .await
            .expect("second sweep");
        assert!(second.flagged.is_empty());
        let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM events")
            .fetch_one(&pool)
            .await
            .expect("event count");
        assert_eq!(count.0, 1);
        drop_schema(&pool, &schema).await;
    }

    #[tokio::test]
    async fn quiet_member_is_flagged_once_per_quiet_spell() {
        let Some((pool, schema)) = test_pool("inactivity_once_per_spell")
            .await
            .expect("test database setup")
        else {
            eprintln!("skipping inactivity_store test: TWO_TEST_DATABASE_URL not set");
            return;
        };
        const DAY_MS: i64 = 86_400_000;
        let start = crate::funnel::parse_iso_millis("2026-01-15T12:00:00.000Z").expect("start");
        let day = |n: i64| crate::funnel::format_iso_millis(start + n * DAY_MS);
        seed_member(&pool, "quiet", &day(0), Some(&day(0)), false, None).await;
        let mut flagged = Vec::new();
        for n in 1..=121 {
            if n == 61 {
                sqlx::query("UPDATE members SET last_active_at = $1::timestamptz")
                    .bind(day(n))
                    .execute(&pool)
                    .await
                    .expect("the member returns");
            }
            let outcome = run_sweep(&pool, &day(n), 14).await.expect("daily sweep");
            if !outcome.flagged.is_empty() {
                flagged.push(n);
            }
        }
        let events: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM events")
            .fetch_one(&pool)
            .await
            .expect("event count");
        drop_schema(&pool, &schema).await;
        assert_eq!(
            flagged,
            [15, 76],
            "one flag for the spell from day 0 and one for the spell from day 61"
        );
        assert_eq!(events, 2);
    }

    #[tokio::test]
    async fn sweep_with_empty_window_writes_no_events() {
        let Some((pool, schema)) = test_pool("tog_15759_inactivity_empty")
            .await
            .expect("test database setup")
        else {
            eprintln!("skipping inactivity_store test: TWO_TEST_DATABASE_URL not set");
            return;
        };
        seed_member(
            &pool,
            "active",
            "2026-07-01T00:00:00.000Z",
            Some("2026-09-06T00:00:00.000Z"),
            false,
            None,
        )
        .await;
        seed_member(&pool, "bot", "2026-07-01T00:00:00.000Z", None, true, None).await;
        let outcome = run_sweep(&pool, "2026-09-07T00:00:00.000Z", 14)
            .await
            .expect("empty sweep");
        assert!(outcome.flagged.is_empty());
        let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM events")
            .fetch_one(&pool)
            .await
            .expect("event count");
        assert_eq!(count.0, 0);
        drop_schema(&pool, &schema).await;
    }
}
