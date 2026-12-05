//! Read-only capacity telemetry. Scrapes render the last sample without SQL.

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::sync::{LazyLock, RwLock};
use std::time::Duration;

use sqlx::{PgPool, Postgres, Transaction};
use tokio::{sync::watch, task::JoinHandle, time::Instant};

const INTERVAL: Duration = Duration::from_secs(900);
const DAY: Duration = Duration::from_secs(86_400);
const SAMPLE_TIMEOUT: Duration = Duration::from_secs(2);

// Kinds outside this fixed vocabulary contribute to `other`.
const KINDS: &str = "
AUTO_MODERATION_ACTION_EXECUTION AUTO_MODERATION_RULE_CREATE AUTO_MODERATION_RULE_DELETE AUTO_MODERATION_RULE_UPDATE
CHANNEL_PINS_UPDATE ENTITLEMENT_CREATE ENTITLEMENT_DELETE ENTITLEMENT_UPDATE GUILD_AUDIT_LOG_ENTRY_CREATE GUILD_BAN_ADD
GUILD_BAN_REMOVE GUILD_EMOJIS_UPDATE GUILD_INTEGRATIONS_UPDATE GUILD_MEMBER_ADD GUILD_MEMBER_REMOVE GUILD_MEMBER_UPDATE
GUILD_SCHEDULED_EVENT_CREATE GUILD_SCHEDULED_EVENT_DELETE GUILD_SCHEDULED_EVENT_UPDATE GUILD_SCHEDULED_EVENT_USER_ADD
GUILD_SCHEDULED_EVENT_USER_REMOVE GUILD_SOUNDBOARD_SOUND_CREATE GUILD_SOUNDBOARD_SOUND_DELETE GUILD_SOUNDBOARD_SOUND_UPDATE
GUILD_SOUNDBOARD_SOUNDS_UPDATE GUILD_STICKERS_UPDATE INTEGRATION_CREATE INTEGRATION_DELETE INTEGRATION_UPDATE
INTERACTION_CREATE INVITE_CREATE INVITE_DELETE MESSAGE_CREATE MESSAGE_DELETE MESSAGE_DELETE_BULK MESSAGE_POLL_CREATE
MESSAGE_POLL_VOTE_ADD MESSAGE_POLL_VOTE_REMOVE MESSAGE_REACTION_ADD MESSAGE_REACTION_REMOVE MESSAGE_REACTION_REMOVE_ALL
MESSAGE_REACTION_REMOVE_EMOJI MESSAGE_UPDATE PRESENCE_UPDATE SNAPSHOT_AUDIT_LOG SNAPSHOT_CHANNEL
SNAPSHOT_PERMISSION_OVERWRITE SNAPSHOT_PIN SNAPSHOT_POLL_VOTER SNAPSHOT_REACTION_USER SNAPSHOT_ROLE SNAPSHOT_THREAD
STAGE_INSTANCE_CREATE STAGE_INSTANCE_DELETE STAGE_INSTANCE_UPDATE SUBSCRIPTION_CREATE SUBSCRIPTION_DELETE SUBSCRIPTION_UPDATE
THREAD_CREATE THREAD_DELETE THREAD_LIST_SYNC THREAD_MEMBER_ADD THREAD_MEMBER_REMOVE THREAD_MEMBER_UPDATE THREAD_UPDATE
TYPING_START_ROLLUP VOICE_CHANNEL_EFFECT_SEND VOICE_CHANNEL_STATUS_UPDATE VOICE_SERVER_UPDATE VOICE_STATE_UPDATE
WEBHOOKS_UPDATE room_created room_deleted room_peak room_renamed
";

#[derive(Default)]
struct Sample {
    enabled: bool,
    timestamp: i64,
    storage: Storage,
    bytes_per_day: f64,
    rollup: Rollup,
}

#[derive(Default)]
struct Storage {
    rows: BTreeMap<String, f64>,
    table_bytes: i64,
    index_bytes: i64,
    backfill_lag: Option<f64>,
}

#[derive(Default, sqlx::FromRow)]
struct Rollup {
    calls: Option<i64>,
    mean_seconds: f64,
    cpu_seconds: Option<f64>,
}

static SAMPLE: LazyLock<RwLock<Sample>> = LazyLock::new(RwLock::default);
#[cfg(test)]
pub(crate) static SAMPLE_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(crate) fn enabled(retention: Option<&str>, capture_flags: [Option<&str>; 3]) -> bool {
    capture_flags
        .into_iter()
        .any(|flag| two_bot::event_capture::enabled(flag, retention))
}

pub(crate) fn start(pool: PgPool, guild: u64, mut stop: watch::Receiver<bool>) -> JoinHandle<()> {
    publish(Sample {
        enabled: true,
        ..Sample::default()
    });
    tokio::spawn(async move {
        tokio::select! {
            biased;
            _ = stop.wait_for(|stopping| *stopping) => {}
            () = run(pool, guild) => {}
        }
    })
}

fn publish(sample: Sample) {
    *SAMPLE.write().unwrap_or_else(|error| error.into_inner()) = sample;
}

async fn run(pool: PgPool, guild: u64) {
    let mut tick = tokio::time::interval(INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut growth = Growth::default();
    loop {
        tick.tick().await;
        let Ok(Ok(storage)) = tokio::time::timeout(SAMPLE_TIMEOUT, storage(&pool, guild)).await
        else {
            continue;
        };
        let bytes_per_day =
            growth.record(Instant::now(), storage.table_bytes + storage.index_bytes);
        let rollup = tokio::time::timeout(SAMPLE_TIMEOUT, rollup(&pool))
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
        publish(Sample {
            enabled: true,
            timestamp: time::OffsetDateTime::now_utc().unix_timestamp(),
            storage,
            bytes_per_day,
            rollup,
        });
    }
}

#[derive(Default)]
struct Growth(VecDeque<(Instant, i64)>);

impl Growth {
    fn record(&mut self, now: Instant, bytes: i64) -> f64 {
        while self.0.get(1).is_some_and(|(at, _)| now - *at >= DAY) {
            self.0.pop_front();
        }
        let rate = self.0.front().map_or(0.0, |(at, previous)| {
            (bytes - previous) as f64 * DAY.as_secs_f64() / (now - *at).as_secs_f64()
        });
        self.0.push_back((now, bytes));
        rate
    }
}

async fn read_only(pool: &PgPool) -> Result<Transaction<'_, Postgres>, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN READ ONLY").await?;
    sqlx::query("SET LOCAL statement_timeout = '350ms'")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

async fn storage(pool: &PgPool, guild: u64) -> Result<Storage, sqlx::Error> {
    let mut tx = read_only(pool).await?;
    let (table_bytes, index_bytes, live_rows): (i64, i64, i64) = sqlx::query_as(
        "SELECT pg_table_size(c.oid), pg_indexes_size(c.oid), greatest(c.reltuples, 0)::bigint
         FROM pg_class c WHERE c.oid = to_regclass('public.event_store')",
    )
    .fetch_one(&mut *tx)
    .await?;
    // Read table-wide ANALYZE estimates for the fixed vocabulary from pg_stats.
    let estimates: Vec<(String, f32)> = sqlx::query_as(
        "SELECT kind, frequency FROM pg_stats s,
             unnest(s.most_common_vals::text::text[], s.most_common_freqs) AS m(kind, frequency)
         WHERE schemaname = 'public' AND tablename = 'event_store' AND attname = 'event_type'
             AND NOT inherited AND kind = ANY($1)",
    )
    .bind(KINDS.split_ascii_whitespace().collect::<Vec<_>>())
    .fetch_all(&mut *tx)
    .await?;
    // The history cursor is updated atomically with each committed page.
    let backfill_lag = sqlx::query_scalar(
        "SELECT CASE WHEN count(*) <= 1024 THEN
              extract(epoch FROM statement_timestamp() - least(statement_timestamp(),
                  max(updated_at) FILTER (WHERE starts_with(family, $1))))::float8
          END FROM (
              SELECT family, updated_at FROM public.backfill_cursors LIMIT 1025
          ) p HAVING bool_or(starts_with(family, $1))",
    )
    .bind(format!("history-metadata:{guild}:"))
    .fetch_optional(&mut *tx)
    .await?
    .flatten();
    tx.commit().await?;
    let mut rows: BTreeMap<_, _> = estimates
        .into_iter()
        .map(|(kind, frequency)| (kind, f64::from(frequency) * live_rows as f64))
        .collect();
    let attributed = rows.values().sum::<f64>();
    rows.insert("other".to_owned(), (live_rows as f64 - attributed).max(0.0));
    Ok(Storage {
        rows,
        table_bytes,
        index_bytes,
        backfill_lag,
    })
}

async fn rollup(pool: &PgPool) -> Result<Rollup, sqlx::Error> {
    let mut tx = read_only(pool).await?;
    let (stat, kcache): (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT max(quote_ident(n.nspname)) FILTER (WHERE e.extname = 'pg_stat_statements'),
                max(quote_ident(n.nspname)) FILTER (WHERE e.extname = 'pg_stat_kcache'
                    AND EXISTS (SELECT FROM pg_proc p WHERE p.pronamespace = n.oid
                        AND p.proname = 'pg_stat_kcache' AND 'top' = ANY(p.proargnames)
                        AND has_function_privilege(p.oid, 'EXECUTE')))
         FROM pg_extension e JOIN pg_namespace n ON n.oid = e.extnamespace
         WHERE e.extname IN ('pg_stat_statements', 'pg_stat_kcache')",
    )
    .fetch_one(&mut *tx)
    .await?;
    let Some(stat) = stat else {
        return Ok(Rollup::default());
    };
    let (cpu, join) = match kcache {
        Some(schema) => (
            "sum(k.exec_user_time + k.exec_system_time)",
            format!("LEFT JOIN {schema}.pg_stat_kcache() k ON (k.dbid, k.userid, k.queryid, k.top) = (s.dbid, s.userid, s.queryid, s.toplevel)"),
        ),
        None => ("NULL::float8", String::new()),
    };
    // Return only aggregates for the current database login.
    let totals = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT sum(s.calls)::bigint AS calls,
                coalesce(sum(s.total_exec_time) / nullif(sum(s.calls), 0) / 1000, 0) AS mean_seconds,
                {cpu} AS cpu_seconds
         FROM {stat}.pg_stat_statements s {join}
         WHERE s.dbid = (SELECT oid FROM pg_database WHERE datname = current_database())
             AND s.userid = (SELECT oid FROM pg_roles WHERE rolname = current_user) AND s.toplevel
             AND starts_with(s.query, 'WITH two_bot_event_store_rollup_bucket AS')"
    )))
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(totals)
}

pub(crate) fn exposition() -> String {
    let sample = SAMPLE.read().unwrap_or_else(|error| error.into_inner());
    let mut out = String::new();
    let storage = &sample.storage;
    let backfill_lag = storage.backfill_lag;
    let rollup = &sample.rollup;
    let mut gauge = |name: &str, value: f64| {
        let _ = writeln!(
            out,
            "# TYPE two_bot_event_store_{name} gauge\ntwo_bot_event_store_{name} {value}"
        );
    };
    let flag = |value| f64::from(u8::from(value));
    gauge("capture_enabled", flag(sample.enabled));
    gauge("sample_timestamp_seconds", sample.timestamp as f64);
    gauge("table_bytes", storage.table_bytes as f64);
    gauge("index_bytes", storage.index_bytes as f64);
    gauge("growth_bytes_per_day", sample.bytes_per_day);
    gauge("backfill_lag_seconds", backfill_lag.unwrap_or(0.0));
    gauge("backfill_lag_observed", flag(backfill_lag.is_some()));
    gauge("rollup_calls", rollup.calls.unwrap_or(0) as f64);
    gauge("rollup_latency_observed", flag(rollup.calls.is_some()));
    gauge("rollup_latency_seconds", rollup.mean_seconds);
    gauge("rollup_cpu_seconds", rollup.cpu_seconds.unwrap_or(0.0));
    gauge("rollup_cpu_observed", flag(rollup.cpu_seconds.is_some()));
    let _ = writeln!(out, "# TYPE two_bot_event_store_rows_estimate gauge");
    for kind in KINDS.split_ascii_whitespace().chain(["other"]) {
        let count = storage.rows.get(kind).copied().unwrap_or_default();
        let _ = writeln!(
            out,
            "two_bot_event_store_rows_estimate{{kind=\"{kind}\"}} {count:.0}"
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizing_is_gated_and_growth_is_signed() {
        assert!(!enabled(Some("execute"), [None, Some("true"), None]));
        assert!(!enabled(Some("dry-run"), [Some("1"), None, None]));
        assert!(enabled(Some("execute"), [None, None, Some("1")]));
        let mut growth = Growth::default();
        let boot = Instant::now();
        assert_eq!(growth.record(boot, 500), 0.0);
        assert_eq!(growth.record(boot + DAY / 2, 600), 200.0);
        assert_eq!(growth.record(boot + DAY, 400), -100.0);
        assert_eq!(growth.record(boot + DAY + DAY / 2, 600), 0.0);
    }

    #[tokio::test]
    async fn sizing_reads_catalogs_and_scoped_backfill_cursor() {
        let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
            assert!(std::env::var_os("GITHUB_ACTIONS").is_none());
            return;
        };
        let db = two_bot_testsupport::TestDatabase::create(&url, &sqlx::migrate::Migrator::DEFAULT)
            .await
            .unwrap();
        let pool = db.pool();
        sqlx::raw_sql("CREATE TABLE event_store (id serial PRIMARY KEY, event_type text NOT NULL);
             CREATE TABLE backfill_cursors (family text PRIMARY KEY, updated_at timestamptz NOT NULL);
             INSERT INTO event_store (event_type) SELECT 'MESSAGE_CREATE' FROM generate_series(1, 50);
             INSERT INTO event_store (event_type) SELECT 'unlisted-sentinel' FROM generate_series(1, 50);
             ANALYZE event_store;
             INSERT INTO backfill_cursors VALUES
               ('history-metadata:7:1', now() - interval '100 seconds'),
               ('history-metadata:7:2', now() - interval '60 seconds'),
               ('history-metadata:77:1', now());")
            .execute(pool).await.unwrap();
        let _sample_guard = SAMPLE_TEST_LOCK.lock().await;
        let (shutdown, stopping) = watch::channel(false);
        let task = start(pool.clone(), 7, stopping);
        let observed = tokio::time::timeout(Duration::from_secs(10), async {
            while SAMPLE.read().unwrap().timestamp == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        shutdown.send(true).unwrap();
        task.await.unwrap();
        let sample = std::mem::take(&mut *SAMPLE.write().unwrap());
        observed.expect("sampler should publish its first snapshot");
        assert!(sample.enabled);
        let storage = sample.storage;
        assert_eq!(storage.rows["MESSAGE_CREATE"], 50.0);
        assert_eq!(storage.rows["other"], 50.0);
        assert!(storage.table_bytes > 0 && storage.index_bytes > 0);
        assert!((60.0..100.0).contains(&storage.backfill_lag.unwrap()));
        assert_eq!(rollup(pool).await.unwrap().calls, None);
        db.close().await.unwrap();
    }
}
