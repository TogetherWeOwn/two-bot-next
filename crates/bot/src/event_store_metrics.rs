//! Read-only capacity telemetry. Scrapes render the last sample without SQL.

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::sync::RwLock;
use std::time::Duration;

use sqlx::{PgPool, Postgres, Transaction};
use tokio::sync::watch;
use tokio::time::Instant;

const INTERVAL: Duration = Duration::from_secs(900);
const DAY: Duration = Duration::from_secs(86_400);
const SAMPLE_TIMEOUT: Duration = Duration::from_secs(2);

// Closed vocabulary. Historical or newly introduced kinds outside this list
// contribute to `other` until they are explicitly added.
const KINDS: &str = "
AUTO_MODERATION_ACTION_EXECUTION AUTO_MODERATION_RULE_CREATE AUTO_MODERATION_RULE_DELETE
AUTO_MODERATION_RULE_UPDATE CHANNEL_PINS_UPDATE ENTITLEMENT_CREATE ENTITLEMENT_DELETE
ENTITLEMENT_UPDATE GUILD_AUDIT_LOG_ENTRY_CREATE GUILD_BAN_ADD GUILD_BAN_REMOVE
GUILD_EMOJIS_UPDATE GUILD_INTEGRATIONS_UPDATE GUILD_MEMBER_ADD GUILD_MEMBER_REMOVE
GUILD_MEMBER_UPDATE GUILD_SCHEDULED_EVENT_CREATE GUILD_SCHEDULED_EVENT_DELETE
GUILD_SCHEDULED_EVENT_UPDATE GUILD_SCHEDULED_EVENT_USER_ADD GUILD_SCHEDULED_EVENT_USER_REMOVE
GUILD_SOUNDBOARD_SOUND_CREATE GUILD_SOUNDBOARD_SOUND_DELETE GUILD_SOUNDBOARD_SOUND_UPDATE
GUILD_SOUNDBOARD_SOUNDS_UPDATE GUILD_STICKERS_UPDATE INTEGRATION_CREATE INTEGRATION_DELETE
INTEGRATION_UPDATE INTERACTION_CREATE INVITE_CREATE INVITE_DELETE MESSAGE_CREATE MESSAGE_DELETE
MESSAGE_DELETE_BULK MESSAGE_POLL_CREATE MESSAGE_POLL_VOTE_ADD MESSAGE_POLL_VOTE_REMOVE
MESSAGE_REACTION_ADD MESSAGE_REACTION_REMOVE MESSAGE_REACTION_REMOVE_ALL
MESSAGE_REACTION_REMOVE_EMOJI MESSAGE_UPDATE PRESENCE_UPDATE SNAPSHOT_AUDIT_LOG SNAPSHOT_CHANNEL
SNAPSHOT_PERMISSION_OVERWRITE SNAPSHOT_PIN SNAPSHOT_POLL_VOTER SNAPSHOT_REACTION_USER
SNAPSHOT_ROLE SNAPSHOT_THREAD STAGE_INSTANCE_CREATE STAGE_INSTANCE_DELETE STAGE_INSTANCE_UPDATE
SUBSCRIPTION_CREATE SUBSCRIPTION_DELETE SUBSCRIPTION_UPDATE THREAD_CREATE THREAD_DELETE
THREAD_LIST_SYNC THREAD_MEMBER_ADD THREAD_MEMBER_REMOVE THREAD_MEMBER_UPDATE THREAD_UPDATE
TYPING_START_ROLLUP VOICE_CHANNEL_EFFECT_SEND VOICE_CHANNEL_STATUS_UPDATE VOICE_SERVER_UPDATE
VOICE_STATE_UPDATE WEBHOOKS_UPDATE room_created room_deleted room_peak room_renamed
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
    other_rows: f64,
    table_bytes: i64,
    index_bytes: i64,
    backfill_lag: Option<f64>,
}

#[derive(Default, sqlx::FromRow)]
struct Rollup {
    calls: i64,
    mean_seconds: f64,
    cpu_seconds: Option<f64>,
}

static SAMPLE: RwLock<Option<Sample>> = RwLock::new(None);

pub(crate) fn enabled(retention: Option<&str>, capture_flags: [Option<&str>; 3]) -> bool {
    capture_flags
        .into_iter()
        .any(|flag| two_bot::event_capture::enabled(flag, retention))
}

pub(crate) fn start(
    pool: PgPool,
    guild: u64,
    shutdown: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    publish(Sample {
        enabled: true,
        ..Sample::default()
    });
    tokio::spawn(run(pool, guild, shutdown))
}

fn publish(sample: Sample) {
    *SAMPLE.write().unwrap_or_else(|error| error.into_inner()) = Some(sample);
}

async fn run(pool: PgPool, guild: u64, mut shutdown: watch::Receiver<bool>) {
    let mut tick = tokio::time::interval(INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut growth = Growth::default();
    loop {
        tokio::select! {
            biased;
            _ = shutdown.wait_for(|stopping| *stopping) => return,
            _ = tick.tick() => {
                if let Ok(Ok(storage)) = tokio::time::timeout(SAMPLE_TIMEOUT, storage(&pool, guild)).await {
                    let bytes_per_day = growth.record(Instant::now(), storage.table_bytes + storage.index_bytes);
                    let rollup = tokio::time::timeout(SAMPLE_TIMEOUT, rollup(&pool))
                        .await.ok().and_then(Result::ok).unwrap_or_default();
                    publish(Sample {
                        enabled: true,
                        timestamp: time::OffsetDateTime::now_utc().unix_timestamp(),
                        storage,
                        bytes_per_day,
                        rollup,
                    });
                }
            }
        }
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
        "SELECT pg_table_size(c.oid), pg_indexes_size(c.oid), pg_stat_get_live_tuples(c.oid)
         FROM pg_class c WHERE c.oid = to_regclass('public.event_store')",
    )
    .fetch_one(&mut *tx)
    .await?;
    // pg_stats exposes ANALYZE's table-wide estimates. The query never scans
    // event_store or returns event values outside the fixed metric vocabulary.
    let estimates: Vec<(String, f32)> = sqlx::query_as(
        "SELECT kind, frequency FROM pg_stats s,
             unnest(s.most_common_vals::text::text[], s.most_common_freqs) AS m(kind, frequency)
         WHERE schemaname = 'public' AND tablename = 'event_store' AND attname = 'event_type'
             AND NOT inherited AND kind = ANY($1)",
    )
    .bind(KINDS.split_ascii_whitespace().collect::<Vec<_>>())
    .fetch_all(&mut *tx)
    .await?;
    // The existing history cursor is updated atomically with a committed page.
    // Its timestamp measures progress staleness during a run.
    let backfill_lag = sqlx::query_scalar(
        "SELECT CASE WHEN count(*) <= 1024 THEN
              greatest(0, extract(epoch FROM statement_timestamp() - max(updated_at)))::float8
          END FROM (
              SELECT updated_at FROM public.backfill_cursors
              WHERE family >= $1 AND family < $2 AND starts_with(family, $1)
              LIMIT 1025
          ) p HAVING count(*) > 0",
    )
    .bind(format!("history-metadata:{guild}:"))
    .bind(format!("history-metadata:{guild};"))
    .fetch_optional(&mut *tx)
    .await?
    .flatten();
    tx.commit().await?;
    let rows: BTreeMap<_, _> = estimates
        .into_iter()
        .map(|(kind, frequency)| (kind, f64::from(frequency) * live_rows as f64))
        .collect();
    let other_rows = (live_rows as f64 - rows.values().sum::<f64>()).max(0.0);
    Ok(Storage {
        rows,
        other_rows,
        table_bytes,
        index_bytes,
        backfill_lag,
    })
}

async fn rollup(pool: &PgPool) -> Result<Rollup, sqlx::Error> {
    let mut tx = read_only(pool).await?;
    let (stat, kcache): (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT max(quote_ident(n.nspname)) FILTER (WHERE e.extname = 'pg_stat_statements'),
                max(quote_ident(n.nspname)) FILTER (WHERE e.extname = 'pg_stat_kcache')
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
    // Only the aggregate exits Postgres. The provider may restrict query
    // stats to the current user, which is also the normal rollup login.
    let totals = sqlx::query_as(&format!(
        "SELECT coalesce(sum(s.calls), 0)::bigint AS calls,
                coalesce(sum(s.total_exec_time) / nullif(sum(s.calls), 0) / 1000, 0) AS mean_seconds,
                {cpu} AS cpu_seconds
         FROM {stat}.pg_stat_statements s {join}
         WHERE s.dbid = (SELECT oid FROM pg_database WHERE datname = current_database())
             AND s.userid = current_user::regrole AND s.toplevel
             AND starts_with(s.query, 'WITH two_bot_event_store_rollup_bucket AS')"
    ))
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(totals)
}

pub(crate) fn append(out: &mut String) {
    let sample = SAMPLE.read().unwrap_or_else(|error| error.into_inner());
    render(out, sample.as_ref().unwrap_or(&Sample::default()));
}

fn render(out: &mut String, sample: &Sample) {
    let storage = &sample.storage;
    let rollup = &sample.rollup;
    let mut gauge = |name: &str, value: f64| {
        let _ = writeln!(
            out,
            "# TYPE two_bot_event_store_{name} gauge\ntwo_bot_event_store_{name} {value}"
        );
    };
    gauge("capture_enabled", f64::from(u8::from(sample.enabled)));
    gauge("sample_timestamp_seconds", sample.timestamp as f64);
    gauge("table_bytes", storage.table_bytes as f64);
    gauge("index_bytes", storage.index_bytes as f64);
    gauge("growth_bytes_per_day", sample.bytes_per_day);
    gauge("backfill_lag_seconds", storage.backfill_lag.unwrap_or(0.0));
    gauge(
        "backfill_lag_observed",
        f64::from(u8::from(storage.backfill_lag.is_some())),
    );
    gauge("rollup_calls", rollup.calls as f64);
    gauge("rollup_latency_seconds", rollup.mean_seconds);
    gauge("rollup_cpu_seconds", rollup.cpu_seconds.unwrap_or(0.0));
    gauge(
        "rollup_cpu_observed",
        f64::from(u8::from(rollup.cpu_seconds.is_some())),
    );
    let _ = writeln!(out, "# TYPE two_bot_event_store_rows_estimate gauge");
    for kind in KINDS.split_ascii_whitespace() {
        let count = storage.rows.get(kind).copied().unwrap_or(0.0);
        let _ = writeln!(
            out,
            "two_bot_event_store_rows_estimate{{kind=\"{kind}\"}} {count:.0}"
        );
    }
    let _ = writeln!(
        out,
        "two_bot_event_store_rows_estimate{{kind=\"other\"}} {:.0}",
        storage.other_rows
    );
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
        let storage = storage(pool, 7).await.unwrap();
        assert_eq!(storage.rows["MESSAGE_CREATE"], 50.0);
        assert_eq!(storage.other_rows, 50.0);
        assert!(storage.table_bytes > 0 && storage.index_bytes > 0);
        assert!((60.0..100.0).contains(&storage.backfill_lag.unwrap()));
        let rollup = rollup(pool).await.unwrap();
        assert_eq!(rollup.calls, 0);
        let mut output = String::new();
        render(
            &mut output,
            &Sample {
                storage,
                rollup,
                ..Sample::default()
            },
        );
        assert!(output.contains("two_bot_event_store_rows_estimate{kind=\"MESSAGE_CREATE\"} 50\n"));
        assert!(!output.contains("unlisted-sentinel"));
        db.close().await.unwrap();
    }
}
