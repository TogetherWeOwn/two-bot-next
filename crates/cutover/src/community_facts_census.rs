//! How many `community_facts` rows the first retention run with an expiry for
//! that table would delete, by class. It only counts.
//!
//! It must match the expiry rule in `retention.rs` exactly, so change both
//! together. Host check-ins (`event_attended`) count as detailed attendance.
//! That class is provisional, and the report says so.

use super::{
    connect,
    deletion_status::{snapshot, unreadable, MAX_CLOCK_SKEW_SECS},
    refuse, tls_policy_from_env, validate_request, verify_target, Request, RunError, Target,
    READ_ONLY_ROLE,
};
use serde_json::{json, Value};
use sqlx::{
    types::{time::OffsetDateTime, Json},
    PgPool,
};
use std::collections::BTreeMap;
use std::sync::{atomic::AtomicUsize, Arc};

/// Production's `V12_EFFECTIVE_AT` in `wrangler/wrangler.toml`. No caller can
/// choose another date, and `scripts/deletion_status.py` compares it with that file.
const PRODUCTION_V12: &str = "2026-12-02T10:21:42Z";

/// `$1` is this host's clock and `$2` the target's v12 date. Without a v12 date
/// only the earlier limits apply. An unreadable date never expires, so it is
/// counted on its own. The FULL JOIN keeps a class this list does not know.
const CENSUS: &str = "
WITH facts AS (
    SELECT event_type, NOT pg_input_is_valid(occurred_at, 'timestamptz') AS unreadable,
        CASE WHEN NOT pg_input_is_valid(occurred_at, 'timestamptz') THEN false
        WHEN event_type = 'event_attended' THEN
            $2::text IS NOT NULL AND occurred_at::timestamptz
                < (now() AT TIME ZONE 'UTC' - make_interval(months => 25)) AT TIME ZONE 'UTC'
            OR occurred_at::timestamptz < now() - make_interval(hours => 90 * 24)
                AND ($2::text IS NULL OR occurred_at::timestamptz < $2::text::timestamptz)
        ELSE
            $2::text IS NOT NULL AND occurred_at::timestamptz
                < (now() AT TIME ZONE 'UTC' - make_interval(months => 13)) AT TIME ZONE 'UTC'
            OR occurred_at::timestamptz < now() - make_interval(days => 30)
                AND ($2::text IS NULL OR occurred_at::timestamptz < $2::text::timestamptz)
        END AS eligible
    FROM public.community_facts
), classes AS (
    SELECT event_type, json_build_object(
        'total', count(facts.event_type),
        'eligible', count(*) FILTER (WHERE eligible),
        'unreadable', count(*) FILTER (WHERE unreadable)) AS counts
    FROM unnest(ARRAY['message_created', 'voice_session_started', 'voice_session_ended',
                      'member_joined', 'rules_accepted', 'event_attended']) AS event_type
    FULL JOIN facts USING (event_type)
    GROUP BY event_type
)
SELECT to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS as_of,
    abs(extract(epoch FROM now() - $1))::float8 AS clock_skew_secs,
    pg_is_in_recovery() AS replica,
    EXISTS (
        SELECT FROM unnest(ARRAY[current_user, session_user]) AS login
        WHERE has_table_privilege(login, 'public.community_facts', 'INSERT, UPDATE, DELETE, TRUNCATE')
    ) AS can_write,
    (SELECT json_object_agg(event_type, counts) FROM classes) AS classes";
const CLASSES: usize = 6;

#[derive(sqlx::FromRow)]
struct Census {
    as_of: String,
    clock_skew_secs: f64,
    replica: bool,
    can_write: bool,
    classes: Json<BTreeMap<String, Value>>,
}

/// Read the counts once. Every failure is a fixed message without a count.
pub async fn run_community_facts_census(req: &Request) -> Result<Value, RunError> {
    if req.apply {
        return refuse("the community facts census only reads; it never runs with --apply");
    }
    validate_request(req)?;
    let options = verify_target(req, tls_policy_from_env()?)?;
    let pool = connect(options, READ_ONLY_ROLE, Arc::new(AtomicUsize::new(0))).await?;
    let result = community_facts_census(&pool, req.target, &req.source_sha).await;
    pool.close().await;
    result
}

/// The report for `target`'s rules, from a pool that is already connected.
pub async fn community_facts_census(
    pool: &PgPool,
    target: Target,
    source_sha: &str,
) -> Result<Value, RunError> {
    let v12 = match target {
        Target::Production => Some(PRODUCTION_V12),
        Target::Staging => None,
    };
    let mut tx = snapshot(pool).await?;
    let census: Census = sqlx::query_as(CENSUS)
        .bind(OffsetDateTime::now_utc())
        .bind(v12)
        .fetch_one(&mut *tx)
        .await
        .map_err(unreadable)?;
    tx.rollback().await.map_err(unreadable)?;
    if census.replica {
        return refuse("a replica can be stale; read the primary");
    }
    if census.can_write {
        return refuse("the login can write community_facts; use the read-only plan login");
    }
    if census.clock_skew_secs > MAX_CLOCK_SKEW_SECS {
        return refuse("the database clock cannot be trusted for ages");
    }
    if census.classes.len() != CLASSES {
        return refuse("community_facts holds a class this report does not know");
    }
    Ok(json!({
        "report": "community-facts",
        "target": target.as_str(),
        "source_sha": source_sha,
        "as_of": census.as_of,
        "v12_effective_at": v12,
        "provisional": ["event_attended"],
        "classes": census.classes.0,
    }))
}
