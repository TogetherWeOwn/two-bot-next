//! Print-only provisioning and read-only effective privilege verification.

use sqlx::{
    postgres::PgConnectOptions, Connection as _, PgConnection, PgPool, Postgres, Transaction,
};

const MATRIX: &str = include_str!("../../../sql/database_role_matrix.sql");
const PLAN: &str = include_str!("../../../sql/database_roles.sql");
const VERIFY: &str = include_str!("../../../sql/verify_database_roles.sql");
const VERIFY_LOGIN: &str = include_str!("../../../sql/verify_runtime_login.sql");

/// Which plan to render. `Full` is the default: every allowlisted object must
/// exist. `Bootstrap` skips relations and sequences absent from the database so
/// a partially migrated database can transfer its existing objects first;
/// existing functions stay strict. Bootstrap can precede the privacy triggers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Full,
    Bootstrap,
}

impl std::str::FromStr for Phase {
    type Err = &'static str;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        match name {
            "full" => Ok(Phase::Full),
            "bootstrap" => Ok(Phase::Bootstrap),
            _ => Err("unknown phase: expected \"full\" or \"bootstrap\""),
        }
    }
}

/// Absent non-function object in the default phase: fail closed.
const FULL_ABSENCE: &str = "        IF obj.kind <> 'function' AND to_regclass(format('%I.%I', obj.schema_name, obj.name)) IS NULL THEN\n            RAISE EXCEPTION 'missing relation: %.%', obj.schema_name, obj.name;\n        END IF;";
/// Absent non-function object in the bootstrap phase: skip, transfer the rest.
const BOOTSTRAP_ABSENCE: &str = "        IF obj.kind <> 'function' AND to_regclass(format('%I.%I', obj.schema_name, obj.name)) IS NULL THEN\n            RAISE NOTICE 'skipping absent relation: %.%', obj.schema_name, obj.name;\n            CONTINUE;\n        END IF;";

/// No connection or execution: the operator reviews and applies this SQL.
#[must_use]
pub fn plan() -> String {
    plan_for_phase(Phase::Full)
}

/// Render the plan for one phase. No connection, execution or credentials.
#[must_use]
pub fn plan_for_phase(phase: Phase) -> String {
    match phase {
        Phase::Full => PLAN
            .replace("-- @matrix", MATRIX)
            .replace("-- @absent_relation", FULL_ABSENCE),
        Phase::Bootstrap => {
            let matrix = format!(
                "SELECT * FROM ({MATRIX}) AS matrix
                 WHERE CASE WHEN name IN ('event_store_check_opt_out()', 'refuse_runtime_history_write()', 'gateway_apply_funnel()', 'gateway_lock_funnel_tables()', 'members_unset_stay_proof()', 'ticket_transcript_keep_promise()', 'leaderboard_hides_advance_revision()')
                         THEN to_regprocedure(format('%I.%s', schema_name, name)) IS NOT NULL
                         ELSE true END"
            );
            PLAN.replace("-- @matrix", &matrix)
                .replace("-- @absent_relation", BOOTSTRAP_ABSENCE)
        }
    }
}

/// Returns every drift finding. No migrations, repairs or role changes.
pub async fn verify(pool: &PgPool) -> Result<Vec<String>, sqlx::Error> {
    let mut tx = read_only(pool).await?;
    let findings = sqlx::query_scalar(sqlx::AssertSqlSafe(verification_sql()))
        .fetch_all(&mut *tx)
        .await?;
    tx.rollback().await?;
    Ok(findings)
}

/// What the connected login itself can do, which group verification cannot
/// show: membership in the runtime group, no owner, migrator or superuser
/// powers, and the runtime's matrix privileges on every table it needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoginCheck {
    /// First 16 hex digits of SHA-256 of `host`, `port`, `database` and
    /// `branch`, each on its own line: the endpoint and port the pool connects
    /// to (host lowercased), the database the server reports, and the branch,
    /// which is the username's suffix after its last dot (PlanetScale routes
    /// `{role}.{branch_id}`; empty without a dot, lowercased). A reader that
    /// holds the expected values recomputes it; the values are never shown.
    pub target: String,
    /// Empty when the login is a correct runtime login. Each names an object
    /// or privilege, never the login or the database.
    pub findings: Vec<String>,
}

/// Check the login in one read-only transaction on a connection of its own,
/// never a pool's: dropping the future closes the socket, so a slow or
/// stalled check holds no connection that member work needs. No writes, no
/// role changes and no migration ledger access.
pub async fn verify_login(options: &PgConnectOptions) -> Result<LoginCheck, sqlx::Error> {
    let host = options.get_host().to_ascii_lowercase();
    let branch = options
        .get_username()
        .rsplit_once('.')
        .map_or_else(String::new, |(_, branch)| branch.to_ascii_lowercase());
    let mut connection = PgConnection::connect_with(options).await?;
    let mut tx = connection.begin().await?;
    sqlx::raw_sql(READ_ONLY).execute(&mut *tx).await?;
    let target = sqlx::query_scalar(
        r"SELECT left(encode(sha256(convert_to(
              concat_ws(E'\n', $1::text, $2::text, current_database(), $3::text), 'UTF8')), 'hex'), 16)",
    )
    .bind(host)
    .bind(options.get_port().to_string())
    .bind(branch)
    .fetch_one(&mut *tx)
    .await?;
    let findings = sqlx::query_scalar(sqlx::AssertSqlSafe(login_verification_sql()))
        .fetch_all(&mut *tx)
        .await?;
    tx.rollback().await?;
    connection.close().await?;
    Ok(LoginCheck { target, findings })
}

/// Transaction-level read-only and fixed search_path prevent accidental writes
/// or resolution through an audit login's custom search path.
async fn read_only(pool: &PgPool) -> Result<Transaction<'static, Postgres>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::raw_sql(READ_ONLY).execute(&mut *tx).await?;
    Ok(tx)
}

const READ_ONLY: &str = "SET TRANSACTION READ ONLY; SET LOCAL search_path = pg_catalog, pg_temp;";

/// Render the read-only verifier with its checked-in grant matrix.
#[must_use]
pub fn verification_sql() -> String {
    VERIFY.replace("-- @matrix", MATRIX)
}

/// Render the login check with its checked-in grant matrix.
#[must_use]
pub fn login_verification_sql() -> String {
    VERIFY_LOGIN.replace("-- @matrix", MATRIX)
}
