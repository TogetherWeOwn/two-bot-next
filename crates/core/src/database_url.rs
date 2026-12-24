//! Validate before SQLx parses a credential-bearing URL. SQLx 0.9 logs both
//! key and value for unrecognized query parameters at WARN, even if parsing
//! later fails. An error sanitizer cannot retract that dependency diagnostic.
//!
//! The same holds for the driver's passfile lookup: parse through
//! `crate::database_tls::connect_options`, which enforces URL parameter
//! validation, TLS policy, and passfile diagnostic silencing in one step.

#[cfg(feature = "db")]
use sqlx::postgres::PgConnectOptions;
#[cfg(feature = "db")]
use std::str::FromStr;
#[cfg(feature = "db")]
use tracing::dispatcher::Dispatch;
#[cfg(feature = "db")]
use tracing::span::{Attributes, Id, Record};
#[cfg(feature = "db")]
use tracing::{Event, Metadata, Subscriber};

/// Reject unsupported parameters without passing their values to SQLx or logs.
/// Supported keys mirror the pinned sqlx-postgres 0.9 URL parser; re-audit this
/// allowlist when upgrading SQLx. Known parameter values remain SQLx's concern.
/// `channel_binding` is a libpq compatibility option: accepted here, but removed
/// by `database_tls::connect_options` because SQLx does not implement channel binding.
pub fn validate(raw: &str) -> Result<(), &'static str> {
    let url = url::Url::parse(raw).map_err(|_| "invalid database URL")?;
    for (key, _) in url.query_pairs() {
        let supported = matches!(
            key.as_ref(),
            "sslmode"
                | "ssl-mode"
                | "sslrootcert"
                | "ssl-root-cert"
                | "ssl-ca"
                | "sslcert"
                | "ssl-cert"
                | "sslkey"
                | "ssl-key"
                | "statement-cache-capacity"
                | "host"
                | "hostaddr"
                | "port"
                | "dbname"
                | "user"
                | "password"
                | "application_name"
                | "channel_binding"
                | "options"
        ) || (key.starts_with("options[") && key.ends_with(']'));
        if !supported {
            return Err("unsupported database URL parameter");
        }
    }
    Ok(())
}

/// Database names that always name production. A restore target carrying one
/// is refused even when `TWO_DATABASE_URL` is unset or names something else.
/// Narrow by design: every name the repo's own scratch flows use (`postgres`,
/// `two_next_*`, `*_test`, `*scratch*`, `*drill*`) stays restorable. Match is
/// exact and case-insensitive; extend only with a code + `docs/backup.md`
/// change so the refusal stays greppable.
const PRODUCTION_DATABASE_NAMES: [&str; 6] = [
    "prod",
    "production",
    "two_prod",
    "two_production",
    "live",
    "two_live",
];

/// What the restore guard can prove about a URL's live-target identity.
#[derive(Debug, PartialEq, Eq)]
enum TargetProof {
    /// Unparsable input or a non-Postgres scheme: the caller falls through
    /// to the existing invalid-URL refusal, which already handles these.
    Unparsed,
    /// Parsable, but the effective target cannot be named exactly the way
    /// the driver and server resolve it: fail closed and refuse.
    Unprovable,
    /// The (host, port, database) the URL actually connects to.
    Known {
        host: String,
        port: u16,
        dbname: String,
    },
}

/// Socket directories compare by path components: the driver builds the socket
/// file as `{dir}/.s.PGSQL.{port}` (`make_socket_path`) and the OS resolves
/// redundant separators, `.` segments, and trailing slashes to the same file,
/// so every spelling of one directory must compare equal. `..` segments pop
/// lexically (over-folding only ever over-refuses a scratch target, never
/// under-refuses a live one). TCP hostnames never reach this function.
fn normalize_socket_dir(value: &str) -> String {
    use std::path::{Component, Path};
    let mut stack: Vec<String> = Vec::new();
    let mut rooted = false;
    for component in Path::new(value).components() {
        match component {
            Component::Prefix(prefix) => {
                stack.push(prefix.as_os_str().to_string_lossy().into_owned());
            }
            Component::RootDir => rooted = true,
            Component::CurDir => {}
            Component::ParentDir => {
                stack.pop();
            }
            Component::Normal(part) => stack.push(part.to_string_lossy().into_owned()),
        }
    }
    let mut normalized = String::new();
    if rooted {
        normalized.push('/');
    }
    normalized.push_str(&stack.join("/"));
    if normalized.is_empty() {
        "/".to_owned()
    } else {
        normalized
    }
}

/// Default port exactly as the driver seeds it: `PGPORT` when it parses as a
/// port, else 5432 (sqlx-postgres `options/mod.rs::new_without_pgpass`).
/// Split from the environment read so tests pin the fallback without
/// mutating process env (which would race parallel tests).
fn default_port_from_env(pgport: Option<&str>) -> u16 {
    pgport.and_then(|v| v.parse().ok()).unwrap_or(5432)
}

/// The restore process's own effective default port: it is the process that
/// connects, so its `PGPORT` is the one that steers a portless URL.
fn default_port() -> u16 {
    default_port_from_env(std::env::var("PGPORT").ok().as_deref())
}

/// Live-target identity for the restore refusal: the (host, port, database)
/// a URL actually connects to, with every spelling variation folded away —
/// or proof that the target cannot be named exactly and must be refused.
///
/// Evasion audit (operator-error threat model; the operator types both URLs):
/// - `postgres://` vs `postgresql://` canonicalized (sqlx accepts both).
/// - Authority host percent-decoded before lowercasing: sqlx decodes a socket
///   host (`postgres://%2Fvar%2Frun%2Fpostgresql/app`), so the encoded and
///   `?host=` spellings of one socket compare equal. A decoded socket path
///   (containing `/`) can never collide with a TCP hostname; DNS is
///   case-insensitive.
/// - Socket directories compare by path components: redundant separators,
///   `.` segments, and trailing slashes all reach the same socket file
///   (`{dir}/.s.PGSQL.{port}`), so every spelling of one directory folds.
/// - A missing port defaults from `PGPORT` exactly as the driver seeds it
///   (unparseable or unset means 5432), so a portless URL cannot evade a
///   live URL on the effective port.
/// - `?host=` / `?hostaddr=`, `?port=`, `?dbname=` folded in (libpq/sqlx let
///   query keys override the authority/path); last value wins, matching
///   option-map collection — except a socket directory (leading `/`) and a
///   plain host never merge: the driver's socket slot is sticky (`host()`
///   never clears `socket()`, `make_socket_path()` prefers it), so a URL naming
///   both spellings is unprovable. Either spelling alone stays comparable.
///   An *empty* `?host=`/`?hostaddr=`/`?dbname=` override is unprovable:
///   sqlx applies it unconditionally (empty host = local socket, empty
///   dbname = the server falls back to the username), so the URL no longer
///   names the target the guard compared.
/// - Userinfo and every other query key ignored, so a different password or
///   `sslmode` cannot evade the comparison.
/// - A missing host (unix-socket URLs such as `postgres:///db?host=...`)
///   compares as the empty string instead of failing open, so query
///   overrides still apply and identical socket targets refuse.
/// - Database is the full path with all leading slashes removed, then
///   percent-decoded — the driver's own rule (sqlx-postgres parses the path
///   with `trim_start_matches('/')`), so `//prod` names `prod` exactly as
///   the connection does. Case preserved (Postgres names are case-sensitive).
/// - An omitted database (empty path and no nonempty `?dbname=`) is
///   unprovable: sqlx seeds it from `PGDATABASE` and Postgres otherwise
///   connects to the database named after the user, so neither the marker
///   list nor the live comparison can be trusted. Name the database
///   explicitly to restore.
/// - Unparsable input or a non-Postgres scheme yields `Unparsed`: the caller
///   falls through to the existing invalid-URL refusal. A parsable URL whose
///   effective target cannot be named exactly yields `Unprovable`: refusing
///   an unnameable restore target is the fail-closed contract.
fn target_identity(raw: &str) -> TargetProof {
    target_identity_with_default_port(raw, default_port())
}

/// [`target_identity`] with an explicit default port, so tests pin `PGPORT`
/// behavior without touching process env.
fn target_identity_with_default_port(raw: &str, default_port: u16) -> TargetProof {
    let url = match url::Url::parse(raw.trim()) {
        Ok(url) => url,
        Err(_) => return TargetProof::Unparsed,
    };
    if url.scheme() != "postgres" && url.scheme() != "postgresql" {
        return TargetProof::Unparsed;
    }
    let authority = percent_encoding::percent_decode_str(url.host_str().unwrap_or_default())
        .decode_utf8_lossy()
        .to_lowercase();
    let mut socket_seen = authority.starts_with('/');
    let mut plain_seen = !socket_seen && !authority.is_empty();
    let mut host = if socket_seen {
        normalize_socket_dir(&authority)
    } else {
        authority
    };
    let mut port = url.port().unwrap_or(default_port);
    let mut dbname = percent_encoding::percent_decode_str(url.path().trim_start_matches('/'))
        .decode_utf8_lossy()
        .into_owned();
    let mut unprovable = false;
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "host" | "hostaddr" | "dbname" if value.is_empty() => {
                unprovable = true;
            }
            "host" | "hostaddr" => {
                let value = value.to_lowercase();
                if value.starts_with('/') {
                    socket_seen = true;
                    host = normalize_socket_dir(&value);
                } else {
                    plain_seen = true;
                    host = value;
                }
            }
            "port" => {
                if let Ok(overridden) = value.parse::<u16>() {
                    port = overridden;
                }
            }
            "dbname" => {
                dbname = value.into_owned();
            }
            _ => {}
        }
    }
    if unprovable || (socket_seen && plain_seen) || dbname.is_empty() {
        return TargetProof::Unprovable;
    }
    TargetProof::Known { host, port, dbname }
}

/// True when `candidate` must be refused as a restore target: it normalizes
/// to the live database, its database name is a production marker, or its
/// effective target cannot be proven different from live (omitted database,
/// empty overrides, socket/host mixes — see `target_identity`). `live` is
/// `TWO_DATABASE_URL`
/// when set; with no live URL only the marker list applies. A live URL that
/// is itself unprovable also refuses: it cannot be proven different from the
/// candidate. Never echoes either input (returns `bool`, not a message).
#[must_use]
pub fn restore_target_is_live(candidate: &str, live: Option<&str>) -> bool {
    let (host, port, dbname) = match target_identity(candidate) {
        TargetProof::Unprovable => return true,
        TargetProof::Unparsed => return false,
        TargetProof::Known { host, port, dbname } => (host, port, dbname),
    };
    if PRODUCTION_DATABASE_NAMES.contains(&dbname.to_lowercase().as_str()) {
        return true;
    }
    let Some(live) = live else {
        return false;
    };
    let (live_host, live_port, live_db) = match target_identity(live) {
        TargetProof::Unprovable => return true,
        TargetProof::Unparsed => return false,
        TargetProof::Known { host, port, dbname } => (host, port, dbname),
    };
    host == live_host && port == live_port && dbname == live_db
}
/// carries the raw file line, which can hold a credential). Re-audit on SQLx
/// upgrades: pinned sqlx-postgres 0.9 logs from `options::pgpass`.
#[cfg(feature = "db")]
fn is_passfile_target(target: &str) -> bool {
    target == "sqlx_postgres::options::pgpass"
}

/// Parse-scoped subscriber: drop only the passfile target, forward everything
/// else to the ambient subscriber. Spans delegate untouched so in-flight
/// instrumentation keeps its identities.
#[cfg(feature = "db")]
struct PassfileSilencer(Dispatch);

#[cfg(feature = "db")]
impl Subscriber for PassfileSilencer {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        !is_passfile_target(metadata.target()) && self.0.enabled(metadata)
    }

    fn new_span(&self, span: &Attributes<'_>) -> Id {
        self.0.new_span(span)
    }

    fn record(&self, span: &Id, values: &Record<'_>) {
        self.0.record(span, values);
    }

    fn record_follows_from(&self, span: &Id, follows: &Id) {
        self.0.record_follows_from(span, follows);
    }

    fn event(&self, event: &Event<'_>) {
        if !is_passfile_target(event.metadata().target()) {
            self.0.event(event);
        }
    }

    fn enter(&self, span: &Id) {
        self.0.enter(span);
    }

    fn exit(&self, span: &Id) {
        self.0.exit(span);
    }

    fn clone_span(&self, id: &Id) -> Id {
        self.0.clone_span(id)
    }

    fn try_close(&self, id: Id) -> bool {
        self.0.try_close(id)
    }
}

#[cfg(any(feature = "db", test))]
fn url_for_sqlx(raw: &str) -> Result<String, &'static str> {
    validate(raw)?;
    let mut url = url::Url::parse(raw).map_err(|_| "invalid database URL")?;
    if !url
        .query_pairs()
        .any(|(key, _)| key == "channel_binding" || key == "hostaddr")
    {
        return Ok(raw.to_owned());
    }
    let mut pairs = Vec::new();
    for (key, value) in url.query_pairs() {
        let key = match &*key {
            "channel_binding" => continue,
            "hostaddr" => {
                value
                    .parse::<std::net::IpAddr>()
                    .map_err(|_| "invalid database URL")?;
                "host".to_owned()
            }
            _ => key.into_owned(),
        };
        pairs.push((key, value.into_owned()));
    }
    url.set_query(None);
    if !pairs.is_empty() {
        url.query_pairs_mut().extend_pairs(pairs);
    }
    Ok(url.into())
}

/// SQLx takes this address from the environment, connects to it whatever host the URL
/// names, and does not report it.
#[cfg(any(feature = "db", test))]
fn refuse_ambient_address(pghostaddr: Option<&std::ffi::OsStr>) -> Result<(), &'static str> {
    match pghostaddr {
        Some(_) => Err("PGHOSTADDR must not be set: the database URL names the server"),
        None => Ok(()),
    }
}

/// Parsed target metadata for pre-connect inspection without exposing a
/// connectable [`PgConnectOptions`].
#[cfg(feature = "db")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseTarget {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub database: Option<String>,
}

/// Inspect a validated database URL's effective target fields without returning
/// connectable options. Runs parameter validation, `PGHOSTADDR` refusal, and
/// silenced passfile parsing so callers that only check host/port/user/database
/// before connecting cannot accidentally open an unfenced connection.
#[cfg(feature = "db")]
pub fn inspect_target(url: &str) -> Result<DatabaseTarget, &'static str> {
    let options = connect_options(url)?;
    Ok(DatabaseTarget {
        host: options.get_host().to_owned(),
        port: options.get_port(),
        username: options.get_username().to_owned(),
        database: options.get_database().map(str::to_owned),
    })
}

/// Crate-private SQLx URL parser behind [`crate::database_tls::connect_options`]
/// and [`inspect_target`]. Drops libpq's `channel_binding`, rewrites `hostaddr`
/// to `host`, refuses ambient `PGHOSTADDR`, and silences passfile diagnostics.
#[cfg(feature = "db")]
pub(crate) fn connect_options(url: &str) -> Result<PgConnectOptions, &'static str> {
    let url = refuse_ambient_address(std::env::var_os("PGHOSTADDR").as_deref())
        .and_then(|()| url_for_sqlx(url))?;
    let current = tracing::dispatcher::get_default(|dispatch| dispatch.clone());
    tracing::subscriber::with_default(PassfileSilencer(current), || {
        PgConnectOptions::from_str(&url).map_err(|_| "invalid database URL")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn planetscale_production_shapes_validate() {
        for raw in [
            "postgresql://migrator.cnfixture01@psdb-fixture-1.pg.psdb.cloud:5432/postgres?sslmode=require",
            "postgresql://migrator.cnfixture01@psdb-fixture-1.pg.psdb.cloud:5432/postgres?sslmode=verify-full",
            "postgresql://fixture-role.cnfixture02:fixture-password@psdb-fixture-2.pg.psdb.cloud:5432/two_bot?sslmode=require&channel_binding=require",
            "postgresql://migrator.cnfixture01@psdb-fixture-1.horizon.psdb.cloud:5432/postgres?sslmode=require",
            "postgres://fixture-role.cnfixture02:fixture-password@psdb-fixture-2.horizon.psdb.cloud/db?sslmode=verify-ca",
            "postgresql://migrator.cnfixture01@psdb-fixture-1.pg.psdb.cloud:5432/postgres?sslmode=require&options[statement_timeout]=5000",
        ] {
            assert!(validate(raw).is_ok(), "{raw}");
        }
    }

    #[test]
    fn an_address_replaces_the_host_that_the_target_checks_see() {
        for (raw, sent) in [
            (
                "postgres://u@staging.invalid/db?hostaddr=203.0.113.7&sslmode=require",
                "postgres://u@staging.invalid/db?host=203.0.113.7&sslmode=require",
            ),
            (
                "postgres://u@staging.invalid/db?hostaddr=2001%3Adb8%3A%3A1",
                "postgres://u@staging.invalid/db?host=2001%3Adb8%3A%3A1",
            ),
        ] {
            assert_eq!(url_for_sqlx(raw).unwrap(), sent);
        }
        for raw in [
            "postgres://u@h/db?hostaddr=production.invalid",
            "postgres://u@h/db?hostaddr=",
        ] {
            assert_eq!(url_for_sqlx(raw), Err("invalid database URL"), "{raw}");
        }
    }

    #[cfg(feature = "db")]
    #[test]
    fn the_parsed_options_name_the_address_they_connect_to() {
        for address in ["203.0.113.7", "2001:db8::1"] {
            let raw = format!("postgres://u:p@staging.invalid/db?hostaddr={address}");
            assert_eq!(connect_options(&raw).unwrap().get_host(), address);
        }
    }

    #[test]
    fn an_ambient_address_is_refused() {
        assert!(refuse_ambient_address(None).is_ok());
        for address in ["203.0.113.7", "", "not-an-address"] {
            assert!(refuse_ambient_address(Some(address.as_ref())).is_err());
        }
    }

    #[test]
    fn restore_refuses_live_valued_target_despite_spelling_variants() {
        let live = "postgres://restore-probe:fixture-live@127.0.0.1:1/two_prod";
        for candidate in [
            live.to_owned(),
            "postgresql://restore-probe:fixture-live@127.0.0.1:1/two_prod".to_owned(),
            "postgres://other-user:other-password@127.0.0.1:1/two_prod".to_owned(),
            "postgres://restore-probe:fixture-live@127.0.0.1:1/two_prod?sslmode=require".to_owned(),
            "  postgres://restore-probe:fixture-live@127.0.0.1:1/two_prod  ".to_owned(),
        ] {
            assert!(
                restore_target_is_live(&candidate, Some(live)),
                "{candidate}"
            );
        }
        assert!(!restore_target_is_live(
            "postgres://restore-probe:fixture-scratch@127.0.0.1:2/scratch_db",
            Some(live)
        ));
    }

    #[test]
    fn restore_normalizes_host_case_default_port_and_query_overrides() {
        assert!(restore_target_is_live(
            "postgres://u:p@DB-HOST:5432/app",
            Some("postgres://u:p@db-host/app")
        ));
        assert!(!restore_target_is_live(
            "postgres://u:p@db-host:5433/app",
            Some("postgres://u:p@db-host/app")
        ));
        assert!(!restore_target_is_live(
            "postgres://u:p@db-host/app2",
            Some("postgres://u:p@db-host/app")
        ));
        assert!(!restore_target_is_live(
            "postgres://u:p@db-host/APP",
            Some("postgres://u:p@db-host/app")
        ));
        assert!(restore_target_is_live(
            "postgres://u:p@decoy-host/decoy?host=db-host&dbname=app",
            Some("postgres://u:p@db-host/app")
        ));
        assert!(restore_target_is_live(
            "postgres://u:p@db-host:9999/app?port=5432",
            Some("postgres://u:p@db-host/app")
        ));
        assert!(!restore_target_is_live(
            "postgres://u:p@db-host:9999/app?port=not-a-port",
            Some("postgres://u:p@db-host/app")
        ));
    }

    #[test]
    fn restore_refuses_targets_that_name_no_database() {
        // An omitted database is unprovable: the driver seeds it from
        // `PGDATABASE` and the server otherwise falls back to the username,
        // so the guard refuses instead of comparing an empty name.
        assert!(restore_target_is_live(
            "postgres://prod@db-host",
            Some("postgres://prod@db-host/prod")
        ));
        assert!(restore_target_is_live("postgres://u:p@db-host/", None));
        assert!(restore_target_is_live(
            "postgres://u:p@db-host",
            Some("postgres://u:p@other/scratch_db")
        ));
        assert!(restore_target_is_live(
            "postgres://u:p@db-host/scratch_db",
            Some("postgres://u:p@db-host")
        ));
    }

    #[test]
    fn restore_refuses_production_marked_names_without_a_live_url() {
        for name in [
            "prod",
            "production",
            "two_prod",
            "two_production",
            "live",
            "two_live",
            "PROD",
            "Two_Prod",
        ] {
            let candidate = format!("postgres://u:p@scratch-host:5432/{name}");
            assert!(restore_target_is_live(&candidate, None), "{candidate}");
            assert!(
                restore_target_is_live(&candidate, Some("postgres://u:p@other/db")),
                "{candidate}"
            );
        }
        for name in ["postgres", "two_next_restore_drill", "scratch_db", "db"] {
            let candidate = format!("postgres://u:p@scratch-host:5432/{name}");
            assert!(!restore_target_is_live(&candidate, None), "{candidate}");
        }
        assert!(!restore_target_is_live("postgres://u:p@h/reproduce", None));
    }

    #[test]
    fn unknown_query_keys_fail_without_echoing_keys_or_values() {
        for query in [
            "api_key=fixture-query-secret&sslmode=invalid",
            "fixture-key-secret=fixture-value-secret",
            "api%5Fkey=fixture-query-secret",
            "options[bad=fixture-query-secret",
        ] {
            let error = validate(&format!("postgres://agent-testdb/db?{query}")).unwrap_err();
            assert_eq!(error, "unsupported database URL parameter");
            assert!(!error.contains("fixture"));
        }
    }

    #[test]
    fn hostile_inputs_never_panic_and_stay_fixed_vocabulary() {
        const INVALID_URL: &str = "invalid database URL";
        const UNSUPPORTED_PARAM: &str = "unsupported database URL parameter";
        let overlong = "a".repeat(70_000);
        let many_unsupported = format!(
            "postgres://agent-testdb/db?{}",
            "x=fixture-secret&".repeat(1_000)
        );
        let cases: Vec<String> = vec![
            String::new(),
            " ".to_owned(),
            "\0".to_owned(),
            "postgres://agent-testdb/db?sslmode=require\r\nInjected: fixture-secret".to_owned(),
            "postgres://agent-testdb/db?api_key=fixture-secret".to_owned(),
            "postgres://agent-testdb/db?fixture-key-secret=fixture-value-secret".to_owned(),
            "postgres://agent-testdb/db?api%5Fkey=fixture-query-secret".to_owned(),
            "postgres://agent-testdb/db?options[bad=fixture-query-secret".to_owned(),
            "postgres://user:fixture-secret@agent-testdb/db?sslmode=require".to_owned(),
            "😀postgres://agent-testdb/db?sslmode=require".to_owned(),
            "postgres://agent-testdb/db?sslmode=\0fixture-secret".to_owned(),
            overlong,
            many_unsupported,
            "http://agent-testdb/db?api_key=fixture-secret".to_owned(),
            "postgres://agent-testdb:99999999999999999999/db".to_owned(),
            "postgres://[::1/db".to_owned(),
            "postgres://agent-testdb/db?sslmode=require%00fixture-secret".to_owned(),
            "postgres://agent-testdb/db?%0d%0a=fixture-secret".to_owned(),
        ];
        for raw in &cases {
            let first = validate(raw);
            assert_eq!(
                validate(raw),
                first,
                "validate must parse deterministically"
            );
            match first {
                Ok(()) => {}
                Err(message) => {
                    assert!(
                        message == INVALID_URL || message == UNSUPPORTED_PARAM,
                        "validate escaped a non-fixed error string"
                    );
                    assert!(!message.contains("fixture"));
                    assert!(!message.contains("SENTINEL"));
                    assert!(!message.contains('\r'));
                    assert!(!message.contains('\n'));
                    assert!(!message.contains('\0'));
                }
            }
        }
        assert!(validate("postgres://user:fixture-secret@agent-testdb/db?sslmode=require").is_ok());
        // Unsupported refuses before SQLx can WARN-log key and value: the
        // refusal is the fixed pre-parse string, never a driver message.
        assert_eq!(
            validate("postgres://agent-testdb/db?api_key=fixture-secret"),
            Err(UNSUPPORTED_PARAM)
        );
    }
}
