//! Does the database still hold data for a server the bot is no longer in?
//!
//! A removal while the bot is down leaves no log line and no queue row, so no
//! record of the removal can prove that none was missed. This compares what is
//! true now instead: the servers Discord says the bot is in, the servers whose
//! rows a purge would delete, and the purge queue. It says nothing about when a
//! server left or whether one left and rejoined. The report names no server and
//! holds no count.
//!
//! The three are not read at one moment: first Discord's list, then one database
//! snapshot, then one direct read per server, all within [`MAX_AGE`]. A server
//! that leaves after the list and is back before its direct read looks like one
//! that never left. So `clear` never shows that membership was unbroken.

use super::{
    check_binding_shape, connect,
    deletion_status::{snapshot, unreadable},
    refuse, tls_policy_from_env, validate_request, verify_target, Request, RunError, Target,
    READ_ONLY_ROLE,
};
use crate::rest::{admission_connect_options, admission_pool, RestClient};
use crate::retention::{guild_purge_predicate, guild_purge_tables};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{postgres::PgConnectOptions, PgConnection, PgPool};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{atomic::AtomicUsize, Arc};
use std::time::{Duration, Instant};
use two_bot_core::{database_tls::TlsPolicy, send_admission::PgSendAdmission};

const QUEUE: &str = "retention_guild_purge_queue";
const PAGE: usize = 200;
const MAX_PAGES: usize = 50;
/// One Discord lookup each. Refused lookups count against the bot's own limit.
const MAX_SERVERS: usize = 100;
/// The oldest Discord answer a verdict may rest on.
const MAX_AGE: Duration = Duration::from_secs(300);

/// Every table in every schema, one line each: its columns with type and
/// nullability, and the physical number of each column the purge's rules name
/// (`$1` is every word of those rules). After a rename the data stays with the
/// number. The other columns are sorted by name, because their number depends on
/// the order in which migrations ran. Views are left out: they hold no data.
const LAYOUT: &str = "
SELECT format('%s.%s %s: %s', nspname, relname, relkind, string_agg(
    concat_ws(' ', attname, format_type(atttypid, atttypmod), CASE WHEN attnotnull THEN 'not null' END,
        CASE WHEN attname = ANY($1) THEN '#' || attnum END), ', ' ORDER BY attname))
FROM pg_class c JOIN pg_namespace n ON n.oid = relnamespace JOIN pg_attribute ON attrelid = c.oid
WHERE relkind IN ('r', 'p', 'm', 'f') AND relpersistence <> 't' AND attnum > 0 AND NOT attisdropped
    AND nspname !~ '^pg_' AND nspname <> 'information_schema'
GROUP BY c.oid, nspname";

/// [`LAYOUT`] as this source's two migration chains create it.
const EXPECTED_LAYOUT: &str = include_str!("absent_servers_layout.txt");

/// Every table keyed by server, as one query over (table, server). A table is
/// read even without a grant, so the read fails instead of showing fewer servers.
const DISCOVER: &str = "
SELECT string_agg(format('SELECT DISTINCT %L AS relation, guild_id::text AS guild FROM public.%I
                          WHERE guild_id IS NOT NULL', c.relname, c.relname), ' UNION ALL ')
FROM pg_class c JOIN pg_attribute a ON a.attrelid = c.oid
WHERE c.relnamespace = 'public'::regnamespace AND c.relkind IN ('r', 'p')
    AND a.attname = 'guild_id' AND NOT a.attisdropped";

/// The runtime group's queue access now, and since when. Postgres keeps no
/// grant history, only when a catalog row last changed. `runtime_group_since`
/// therefore covers grants stored in the table's and the schema's own rows,
/// to the group or to PUBLIC. It is null when any needed grant reaches the group
/// another way, or the server records no commit times. It rounds up, so it
/// never claims access before the grant was committed.
const ACCESS: &str = "
WITH runtime AS (SELECT oid FROM pg_roles WHERE rolname = 'two_bot_runtime'),
granted AS (
    SELECT xmin, relacl AS acl, ARRAY['SELECT', 'INSERT', 'DELETE'] AS needed
    FROM pg_class WHERE oid = 'public.retention_guild_purge_queue'::regclass
    UNION ALL
    SELECT xmin, nspacl, ARRAY['USAGE'] FROM pg_namespace WHERE nspname = 'public'
),
dated AS (
    SELECT CASE WHEN current_setting('track_commit_timestamp')::boolean
            AND needed <@ ARRAY(SELECT privilege_type FROM aclexplode(acl)
                                WHERE grantee IN (0, (SELECT oid FROM runtime)))
        THEN pg_xact_commit_timestamp(xmin) END AS at FROM granted
)
SELECT pg_is_in_recovery() AS replica,
    current_setting('default_transaction_read_only')::boolean AS read_only,
    to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS as_of,
    COALESCE((SELECT has_schema_privilege(oid, 'public', 'USAGE')
        AND has_table_privilege(oid, 'public.retention_guild_purge_queue', 'SELECT')
        AND has_table_privilege(oid, 'public.retention_guild_purge_queue', 'INSERT')
        AND has_table_privilege(oid, 'public.retention_guild_purge_queue', 'DELETE')
        FROM runtime), false) AS writable,
    (SELECT to_char(min(installed_on) AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')
        FROM public._sqlx_migrations WHERE success AND description = 'retention queues') AS migration_started_at,
    (SELECT CASE WHEN bool_and(at IS NOT NULL)
        THEN to_char(date_trunc('second', max(at)) AT TIME ZONE 'UTC' + interval '1 second',
                     'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') END
        FROM dated) AS runtime_group_since";

/// Whether a login can use the bot's send lane and nothing else.
const LANE_LOGIN: &str = include_str!("../../../sql/verify_send_admission_login.sql");

#[derive(sqlx::FromRow)]
struct Access {
    replica: bool,
    /// Whether the server applied the setting this session was opened with.
    read_only: bool,
    as_of: String,
    writable: bool,
    migration_started_at: Option<String>,
    runtime_group_since: Option<String>,
}

#[derive(Debug, Default, Clone, Copy)]
struct Held {
    /// Rows a purge would delete.
    purgeable: bool,
    queued: bool,
    /// Rows a purge would leave.
    kept: bool,
}

struct Database {
    access: Access,
    servers: BTreeMap<u64, Held>,
    /// Some table keyed by server cannot be read. No verdict rests on it.
    /// A row's server is not a Discord id, so nothing can say whether the bot is in it.
    malformed: bool,
}

/// Read once. `application_id` pins the bot whose membership this token shows.
pub async fn run_absent_servers(req: &Request, application_id: &str) -> Result<Value, RunError> {
    if req.target != Target::Staging {
        return refuse("the absent server check reads staging only");
    }
    if req.apply {
        return refuse("the absent server check only reads; it never runs with --apply");
    }
    validate_request(req)?;
    let tls = tls_policy_from_env()?;
    let options = verify_target(req, tls)?;
    let declared = declared_servers()?;
    let (rest, lane) = discord(req, &options, tls).await?;
    let result = look(req, options, &rest, application_id, &declared).await;
    lane.close().await;
    result
}

/// The servers this run may ask Discord about.
fn declared_servers() -> Result<BTreeSet<u64>, RunError> {
    let raw = std::env::var("STAGING_ABSENCE_SERVERS").unwrap_or_default();
    match raw.split(',').map(server_id).collect() {
        Some(declared) => Ok(declared),
        None => refuse("STAGING_ABSENCE_SERVERS must list the ids of the declared servers"),
    }
}

fn server_id(raw: &str) -> Option<u64> {
    let id: u64 = raw.parse().ok()?;
    (id > 0 && id.to_string() == raw).then_some(id)
}

/// Discord through the lane the bot itself sends through, in the database that is
/// read. The lane needs a write, so it has its own login that can do only that.
async fn discord(
    req: &Request,
    reading: &PgConnectOptions,
    tls: TlsPolicy,
) -> Result<(RestClient, PgPool), RunError> {
    let set = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    let Some(token) = set("DISCORD_TOKEN") else {
        return refuse("DISCORD_TOKEN is required");
    };
    let base = std::env::var("DISCORD_API_BASE").ok();
    // Only a loopback stand-in may take Discord's place.
    if base.as_deref().is_some_and(|base| {
        base.strip_prefix("http://127.0.0.1:")
            .is_none_or(|port| port.parse::<u16>().is_err())
    }) {
        return refuse("DISCORD_API_BASE must be loopback");
    }
    let Some(url) = set("TWO_DATABASE_URL") else {
        return refuse("TWO_DATABASE_URL is required: Discord is read through the bot's send lane");
    };
    let options =
        admission_connect_options(&url, tls).map_err(|m| RunError::Refused(m.to_owned()))?;
    let place = |options: &PgConnectOptions| {
        let host = options.get_host().to_ascii_lowercase();
        (host, options.get_database().map(str::to_owned))
    };
    if place(&options) != place(reading) {
        return refuse("TWO_DATABASE_URL must name the database that is read");
    }
    check_binding_shape(req, &options)?;
    // Added last, so it wins over an environment that starts every session read-only.
    let options = options.options([("default_transaction_read_only", "off")]);
    let unavailable = || RunError::Refused("the send lane is unavailable".to_owned());
    let pool = admission_pool(options).await.map_err(|_| unavailable())?;
    let narrow: Option<bool> = sqlx::query_scalar(LANE_LOGIN)
        .fetch_one(&pool)
        .await
        .map_err(|_| unavailable())?;
    if narrow != Some(true) {
        return refuse("the TWO_DATABASE_URL login must be able to use the send lane only");
    }
    let gate = PgSendAdmission::new(pool.clone(), &token).map_err(|_| unavailable())?;
    Ok((
        RestClient::with_admission(token, base, Arc::new(gate)),
        pool,
    ))
}

async fn look(
    req: &Request,
    options: PgConnectOptions,
    rest: &RestClient,
    application_id: &str,
    declared: &BTreeSet<u64>,
) -> Result<Value, RunError> {
    let started = Instant::now();
    let mut reasons = BTreeSet::new();
    let listed = match listed(rest, application_id).await? {
        Ok(listed) => Some(listed),
        Err(reason) => {
            reasons.insert(reason);
            None
        }
    };
    if listed
        .iter()
        .flatten()
        .any(|server| !declared.contains(server))
    {
        return Err(RunError::Undeclared);
    }
    // Added last, so it wins over the URL, the environment and the login's own setting.
    let options = options.options([("default_transaction_read_only", "on")]);
    let pool = connect(options, READ_ONLY_ROLE, Arc::new(AtomicUsize::new(0))).await?;
    let database = read(&pool).await;
    pool.close().await;
    let database = database?;
    if database
        .servers
        .keys()
        .any(|server| !declared.contains(server))
    {
        return Err(RunError::Undeclared);
    }

    let mut joined = BTreeMap::new();
    if database.servers.len() > MAX_SERVERS {
        reasons.insert("too_many_servers");
    } else if listed.is_some() {
        for server in database.servers.keys() {
            joined.insert(*server, is_member(rest, *server).await);
        }
    }
    if started.elapsed() > MAX_AGE {
        reasons.insert("stale_membership");
    }
    Ok(report(
        req,
        &database,
        &listed.unwrap_or_default(),
        &joined,
        reasons,
    ))
}

fn report(
    req: &Request,
    database: &Database,
    listed: &BTreeSet<u64>,
    joined: &BTreeMap<u64, Option<bool>>,
    mut reasons: BTreeSet<&'static str>,
) -> Value {
    let mut findings = BTreeSet::new();
    let mut kept = false;
    for (server, member) in joined {
        let held = database.servers[server];
        match member {
            None => {
                reasons.insert("membership_unavailable");
            }
            // The list and the direct read are separate answers. A short, old or
            // changing list shows up here instead of deciding the verdict.
            Some(member) if *member != listed.contains(server) => {
                reasons.insert("membership_disagrees");
            }
            Some(true) if held.queued => {
                findings.insert("member_queued");
            }
            Some(true) => {}
            Some(false) => {
                kept |= held.kept;
                if held.queued {
                    findings.insert("absent_queued");
                } else if held.purgeable {
                    findings.insert("absent_not_queued");
                }
            }
        }
    }
    if database.malformed {
        reasons.insert("malformed_server");
    }
    if !database.access.writable {
        reasons.insert("queue_not_writable");
    }
    let state = if !findings.is_empty() {
        "open"
    } else if !reasons.is_empty() {
        "unverified"
    } else {
        "clear"
    };
    json!({
        "report": "absent-servers",
        "target": req.target.as_str(),
        "source_sha": req.source_sha,
        "as_of": database.access.as_of,
        "state": state,
        "findings": findings,
        "kept_after_purge": if kept {
            "present"
        } else if reasons.is_empty() {
            "none"
        } else {
            "unknown"
        },
        "queue_access": {
            "runtime_group_now": database.access.writable,
            "runtime_group_since": database.access.runtime_group_since,
            "migration_started_at": database.access.migration_started_at,
        },
        "reasons": reasons,
    })
}

/// Every word of the purge's rules: the queue, the tables a purge deletes from,
/// the tables it looks a server up in, and the columns it matches on.
fn purge_words(purged: &[String]) -> Vec<String> {
    let mut words = vec![QUEUE.to_owned()];
    words.extend_from_slice(purged);
    for table in purged {
        words.extend(
            guild_purge_predicate(table)
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .map(str::to_owned),
        );
    }
    words
}

/// How this database differs from what the migrations create, as lines of
/// `absent_servers_layout.txt` to remove (`-`) and add (`+`). Any difference
/// means a server's rows could be somewhere the check does not read.
pub async fn layout_changes(conn: &mut PgConnection) -> Result<Vec<String>, sqlx::Error> {
    let found: BTreeSet<String> = sqlx::query_scalar(LAYOUT)
        .bind(purge_words(&guild_purge_tables()))
        .fetch_all(conn)
        .await?
        .into_iter()
        .collect();
    let expected: BTreeSet<String> = EXPECTED_LAYOUT.lines().map(str::to_owned).collect();
    let gone = expected.difference(&found).map(|line| format!("- {line}"));
    let new = found.difference(&expected).map(|line| format!("+ {line}"));
    Ok(gone.chain(new).collect())
}

async fn read(pool: &PgPool) -> Result<Database, RunError> {
    let mut tx = snapshot(pool).await?;
    // Row security of migration 0512 hides no row from this role. Any other could.
    let hiding: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM pg_policy WHERE polname <> 'leaderboards_closed')",
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(unreadable)?;
    if hiding {
        return refuse("row security could hide rows");
    }
    // The purge predicates name their tables without a schema.
    sqlx::raw_sql(
        "SET LOCAL row_security = on; SET LOCAL statement_timeout = '60s'; SET LOCAL search_path = pg_catalog, public, pg_temp;",
    )
    .execute(&mut *tx)
    .await
    .map_err(unreadable)?;
    let access: Access = sqlx::query_as(ACCESS)
        .fetch_one(&mut *tx)
        .await
        .map_err(unreadable)?;
    if access.replica {
        return refuse("a replica can be stale; read the primary");
    }
    if !access.read_only {
        return refuse("the server did not start this session read-only");
    }
    // First, so a table nobody knows is named as such and not as one it cannot read.
    let changes = layout_changes(&mut tx).await.map_err(unreadable)?;
    if !changes.is_empty() {
        let layout = hex::encode(Sha256::digest(changes.join("\n")));
        return Err(RunError::Failed(
            format!("database shape unsupported [layout={layout}]"),
            Value::Null,
        ));
    }
    let purged = guild_purge_tables();
    let discover: Option<String> = sqlx::query_scalar(DISCOVER)
        .fetch_one(&mut *tx)
        .await
        .map_err(unreadable)?;
    let rows: Vec<(String, String)> =
        sqlx::query_as(sqlx::AssertSqlSafe(discover.unwrap_or_default()))
            .fetch_all(&mut *tx)
            .await
            .map_err(unreadable)?;

    let mut malformed = false;
    let mut found: BTreeMap<u64, Held> = BTreeMap::new();
    for (relation, guild) in rows {
        let Some(server) = server_id(&guild) else {
            malformed = true;
            continue;
        };
        let held = found.entry(server).or_default();
        if relation == QUEUE {
            held.queued = true;
        } else if !purged.contains(&relation) {
            held.kept = true;
        }
    }

    // Reads every table a purge deletes from, even with no server to ask about,
    // so a missing table or grant fails here and never reads as "no data".
    let mut purgeable = Vec::new();
    let mut spared = vec!["false".to_owned()];
    for table in &purged {
        let predicate = guild_purge_predicate(table).replace("$1", "asked.guild");
        // A purge deletes only some of this table's rows for a server.
        if let Some(only) = predicate.strip_prefix("guild_id = asked.guild AND ") {
            spared.push(format!(
                "EXISTS (SELECT FROM {table} WHERE guild_id = asked.guild AND ({only}) IS NOT TRUE)"
            ));
        }
        purgeable.push(format!("EXISTS (SELECT FROM {table} WHERE {predicate})"));
    }
    let rows: Vec<(String, bool, bool)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT guild, {}, {} FROM unnest($1::text[]) AS asked(guild)",
        purgeable.join(" OR "),
        spared.join(" OR ")
    )))
    .bind(found.keys().map(u64::to_string).collect::<Vec<_>>())
    .fetch_all(&mut *tx)
    .await
    .map_err(unreadable)?;
    tx.rollback().await.map_err(unreadable)?;

    for (guild, purgeable, spared) in rows {
        if let Some(held) = guild.parse().ok().and_then(|server| found.get_mut(&server)) {
            held.purgeable = purgeable;
            held.kept |= spared;
        }
    }
    Ok(Database {
        access,
        servers: found,
        malformed,
    })
}

/// Discord's answer about the bot or one server: the thing asked for, or a refusal.
#[derive(Deserialize)]
struct Answer {
    id: Option<String>,
    /// Discord knows the server but cannot serve it now.
    #[serde(default)]
    unavailable: bool,
    code: Option<u64>,
}

/// Every server Discord lists for this bot, or why the list is not complete.
async fn listed(
    rest: &RestClient,
    application_id: &str,
) -> Result<Result<BTreeSet<u64>, &'static str>, RunError> {
    const UNAVAILABLE: &str = "membership_unavailable";
    let Some(me) = get::<Answer>(rest, "users/@me").await else {
        return Ok(Err(UNAVAILABLE));
    };
    if me.id.as_deref() != Some(application_id) {
        return refuse("the Discord token belongs to another bot");
    }
    let mut servers = BTreeSet::new();
    let mut after = 0;
    for _ in 0..MAX_PAGES {
        let path = format!("users/@me/guilds?limit={PAGE}&after={after}");
        let Some(page) = get::<Vec<Answer>>(rest, &path).await else {
            return Ok(Err(UNAVAILABLE));
        };
        for server in &page {
            match server.id.as_deref().map(str::parse) {
                Some(Ok(id)) if id > after && !server.unavailable => {
                    servers.insert(id);
                    after = id;
                }
                _ => return Ok(Err("partial_membership")),
            }
        }
        if page.len() < PAGE {
            return Ok(Ok(servers));
        }
    }
    Ok(Err("partial_membership"))
}

async fn get<T: serde::de::DeserializeOwned>(rest: &RestClient, path: &str) -> Option<T> {
    match rest.read_once(path).await {
        Ok((200, body)) => serde_json::from_slice(&body).ok(),
        _ => None,
    }
}

/// Whether the bot is in this server now. `None` is an outage or any answer
/// other than Discord's own "you are in it" or "you are not".
async fn is_member(rest: &RestClient, server: u64) -> Option<bool> {
    let (status, body) = rest.read_once(&format!("guilds/{server}")).await.ok()?;
    let answer: Answer = serde_json::from_slice(&body).ok()?;
    match (status, answer.id, answer.code) {
        (200, Some(id), None) if id == server.to_string() && !answer.unavailable => Some(true),
        // Missing Access, Unknown Guild.
        (403, None, Some(50001)) | (404, None, Some(10004)) => Some(false),
        _ => None,
    }
}
