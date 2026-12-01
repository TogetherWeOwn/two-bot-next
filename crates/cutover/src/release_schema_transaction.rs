//! Protected atomic schema expansions and attendance recovery.

use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::{
    migrate::{Migrate, Migrator},
    Acquire, PgConnection, PgPool,
};

use super::{read_ledger, read_store_ledger, reconcile, Chain, LedgerRow, RunError, MIGRATOR_ROLE};

const CUTOVER: [i64; 5] = [475, 479, 480, 481, 482];
const STORE: [i64; 1] = [478];
const MATRIX: &str = include_str!("../../../sql/release_schema_0482_matrix.sql");
const INVERSE: &str = include_str!("../../../sql/release_schema_inverse.sql");
const WEB_CONTRACT: &str = include_str!("../../../sql/web_v1.sql");
const EXPANSION_GRANTS: &str = include_str!("../../../sql/release_schema_0502_grants.sql");
const EXPANSION_MATRIX: &str = include_str!("../../../sql/release_schema_0502_matrix.sql");
const EXPANSION_CUTOVER: [i64; 13] = [
    483, 484, 485, 486, 488, 489, 491, 492, 495, 496, 497, 499, 502,
];
const EXPANSION_STORE: [i64; 1] = [490];
const GRANTS: &str = "
    GRANT SELECT, INSERT, DELETE ON public.voice_heat_hours TO two_bot_runtime;
    GRANT SELECT, INSERT, UPDATE, DELETE ON public.event_attendance_windows, public.event_voice_sessions TO two_bot_runtime;
    GRANT SELECT ON public.event_attendance_windows, public.event_voice_sessions TO two_bot_migrator_ro;
    GRANT USAGE, SELECT ON SEQUENCE public.event_voice_sessions_id_seq TO two_bot_runtime;
    GRANT SELECT, INSERT, UPDATE ON public.live_sequence_watermarks TO two_bot_runtime;
    GRANT SELECT ON public.live_sequence_watermarks TO two_bot_migrator_ro;
    GRANT SELECT ON web_v1.voice_heat TO two_web_reader;
";

fn failure(stage: &str) -> RunError {
    RunError::Failed(stage.to_owned(), Value::Null)
}

pub(super) fn cutover_pending(retained: bool) -> &'static [i64] {
    if retained {
        &CUTOVER[1..]
    } else {
        &CUTOVER
    }
}

pub(super) fn release_pending(cutover: &[i64], store: &[i64]) -> bool {
    store == STORE && (cutover == cutover_pending(false) || cutover == cutover_pending(true))
}

pub(super) fn expansion_pending(cutover: &[i64], store: &[i64]) -> bool {
    cutover == EXPANSION_CUTOVER && store == EXPANSION_STORE
}

pub(super) fn touches_expansion(cutover: &[i64], store: &[i64]) -> bool {
    cutover
        .iter()
        .any(|version| EXPANSION_CUTOVER.contains(version))
        || store
            .iter()
            .any(|version| EXPANSION_STORE.contains(version))
}

const fn release_limit(chain: Chain) -> i64 {
    match chain {
        Chain::Cutover => CUTOVER[CUTOVER.len() - 1],
        Chain::Store => STORE[STORE.len() - 1],
    }
}

pub(super) fn source_is_release(cutover: &Migrator, store: &Migrator) -> bool {
    [(Chain::Cutover, cutover), (Chain::Store, store)]
        .into_iter()
        .all(|(chain, source)| source.iter().all(|m| m.version <= release_limit(chain)))
}

// Scope historical operations to their release inventory. An applied later
// version remains visible in the ledger and reconcile rejects it.
pub(super) fn release_migrator(chain: Chain) -> Result<Migrator, RunError> {
    scoped_migrator(chain, release_limit(chain))
}

/// Keep the trusted runner scoped to the expansion's reviewed source.
#[doc(hidden)]
pub fn expansion_migrator(chain: Chain) -> Result<Migrator, RunError> {
    let limit = match chain {
        Chain::Cutover => EXPANSION_CUTOVER[EXPANSION_CUTOVER.len() - 1],
        Chain::Store => EXPANSION_STORE[EXPANSION_STORE.len() - 1],
    };
    scoped_migrator(chain, limit)
}

fn scoped_migrator(chain: Chain, limit: i64) -> Result<Migrator, RunError> {
    let source = chain.migrator().map_err(RunError::Refused)?;
    Ok(Migrator::with_migrations(
        source
            .iter()
            .filter(|m| m.version <= limit)
            .cloned()
            .collect(),
    ))
}

/// Render the pinned POST verifier for the checked-in recovery bundle.
#[doc(hidden)]
pub fn release_verification_sql() -> String {
    super::AUDIT_VERIFY.replace("-- @matrix", MATRIX)
}

/// Render the role verifier against the historical expansion matrix.
#[doc(hidden)]
pub fn expansion_verification_sql() -> String {
    super::AUDIT_VERIFY.replace("-- @matrix", EXPANSION_MATRIX)
}

async fn ledgers(conn: &mut PgConnection) -> Result<(Vec<LedgerRow>, Vec<LedgerRow>), RunError> {
    let cutover = read_ledger(conn)
        .await
        .map_err(|_| failure("release cutover ledger read failed"))?;
    let store = read_store_ledger(conn)
        .await
        .map_err(|_| failure("release store ledger read failed"))?;
    Ok((cutover, store))
}

fn legacy_verifier() -> String {
    // All existing grants stay in place. The inverse drops only these
    // release-created objects, along with their grants.
    let matrix = MATRIX.trim_end().trim_end_matches(';');
    let legacy = format!(
        "SELECT * FROM ({matrix}) AS matrix WHERE (schema_name, name) NOT IN (
            ('public', 'voice_heat_hours'), ('public', 'event_attendance_windows'),
            ('public', 'event_voice_sessions'), ('public', 'event_voice_sessions_id_seq'),
            ('public', 'live_sequence_watermarks'), ('web_v1', 'voice_heat')
        )"
    );
    super::AUDIT_VERIFY.replace("-- @matrix", &legacy)
}

async fn release_roles_clean(conn: &mut PgConnection, query: String) -> Result<bool, RunError> {
    let finding: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(query))
        .fetch_optional(conn)
        .await
        .map_err(|_| failure("release role readback failed"))?;
    Ok(finding.is_none())
}

async fn legacy_schema(conn: &mut PgConnection, require_pre: bool) -> Result<bool, RunError> {
    sqlx::query_scalar(
        "SELECT COALESCE((SELECT contract_version FROM public.web_contract_meta WHERE singleton) = '1.0', false)
            AND to_regclass('web_v1.voice_heat') IS NULL
            AND to_regclass('public.voice_heat_hours') IS NULL
            AND to_regclass('public.event_attendance_windows') IS NULL
            AND to_regclass('public.event_voice_sessions') IS NULL
            AND to_regclass('public.event_voice_sessions_id_seq') IS NULL
            AND to_regclass('public.live_sequence_watermarks') IS NULL
            AND (NOT $1 OR NOT EXISTS (SELECT FROM pg_attribute
                WHERE attrelid = 'public.event_instance_windows'::regclass
                  AND attname = 'attendance_recovered_at' AND NOT attisdropped))
            AND EXISTS (SELECT FROM pg_attribute
                WHERE attrelid = 'public.internal_action_log'::regclass AND attname = 'intent_id' AND attnotnull AND NOT attisdropped)
            AND NOT EXISTS (SELECT FROM pg_attribute WHERE attrelid = 'public.internal_action_log'::regclass
                AND attname IN ('delivery_hash', 'from_channel_id', 'request_id') AND NOT attisdropped)
            AND EXISTS (SELECT FROM pg_constraint WHERE conrelid = 'public.internal_action_log'::regclass
                AND conname = 'internal_action_log_outcome_check' AND contype = 'c' AND convalidated
                AND pg_get_expr(conbin, conrelid) = '(outcome = ANY (ARRAY[''created''::text, ''updated''::text, ''cancelled''::text]))')
            AND NOT EXISTS (SELECT FROM pg_constraint WHERE conrelid = 'public.internal_action_log'::regclass
                AND conname = 'internal_action_log_receipt_check')",
    )
    .bind(require_pre)
    .fetch_one(conn)
    .await
    .map_err(|_| failure("release restored schema read failed"))
}

async fn attendance_fence(conn: &mut PgConnection) -> Result<Vec<u8>, RunError> {
    sqlx::query_scalar(
        "SELECT timestamptz_send(installed_on) FROM public._sqlx_migrations
         WHERE version = 475 AND description = 'attendance recovery boundary'
           AND success AND isfinite(installed_on)",
    )
    .fetch_one(conn)
    .await
    .map_err(|_| failure("release attendance fence readback failed"))
}

async fn retained_attendance_schema(conn: &mut PgConnection) -> Result<bool, RunError> {
    // Match the post-0475 catalog contract in attendance_0475_readback.sql.
    sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT FROM pg_class c
            JOIN pg_attribute a ON a.attrelid = c.oid AND NOT a.attisdropped
                               AND a.attname = 'attendance_recovered_at'
            JOIN pg_attrdef d ON d.adrelid = c.oid AND d.adnum = a.attnum
            WHERE c.oid = to_regclass('public.event_instance_windows')
              AND c.relkind = 'r' AND NOT c.relrowsecurity AND NOT c.relhassubclass
              AND a.atttypid = 'timestamptz'::regtype AND NOT a.attnotnull
              AND pg_get_expr(d.adbin, d.adrelid) = 'CURRENT_TIMESTAMP'
        )",
    )
    .fetch_one(conn)
    .await
    .map_err(|_| failure("release attendance schema readback failed"))
}

async fn release_ledger_owner(conn: &mut PgConnection) -> Result<bool, RunError> {
    sqlx::query_scalar(
        "SELECT current_user::text = $1 AND count(*) = 2 FROM pg_class
           WHERE oid IN ('public._sqlx_migrations'::regclass, 'public._two_bot_migrations'::regclass)
             AND pg_get_userbyid(relowner)::text = $1",
    )
    .bind(MIGRATOR_ROLE)
    .fetch_one(conn)
    .await
    .map_err(|_| failure("release ledger ownership read failed"))
}

pub(super) async fn retained_fence(conn: &mut PgConnection) -> Result<String, RunError> {
    if retained_attendance_schema(conn).await? {
        return Ok(hex::encode(Sha256::digest(attendance_fence(conn).await?)));
    }
    Err(failure("release attendance schema changed"))
}

async fn pre_schema(conn: &mut PgConnection, original: bool) -> Result<bool, RunError> {
    Ok(
        legacy_schema(conn, original).await?
            && release_roles_clean(conn, legacy_verifier()).await?,
    )
}

async fn expanded_schema(conn: &mut PgConnection) -> Result<bool, RunError> {
    // SHA-256 of the deparsed 0481 predicates in UTF-8. The constraints may
    // be validated later, so check the predicates and enforcement separately.
    let expanded: bool = sqlx::query_scalar(
        "SELECT COALESCE((SELECT contract_version FROM public.web_contract_meta WHERE singleton) = '1.1', false)
           AND to_regclass('web_v1.voice_heat') IS NOT NULL
           AND EXISTS (SELECT FROM pg_attribute
               WHERE attrelid = 'public.internal_action_log'::regclass
                 AND attname = 'intent_id' AND NOT attisdropped AND NOT attnotnull)
           AND (SELECT count(*) = 3 FROM pg_attribute
               WHERE attrelid = 'public.internal_action_log'::regclass
                 AND attname IN ('delivery_hash', 'from_channel_id', 'request_id')
                 AND NOT attisdropped AND atttypid = 'pg_catalog.text'::regtype)
           AND (SELECT count(*) = 2 FROM pg_constraint c
               WHERE conrelid = 'public.internal_action_log'::regclass AND contype = 'c'
                 AND COALESCE((to_jsonb(c)->>'conenforced')::boolean, true)
                 AND encode(sha256(convert_to(pg_get_expr(conbin, conrelid), 'UTF8')), 'hex') =
                     CASE conname
                         WHEN 'internal_action_log_outcome_check' THEN 'e068ae014673f22a192652ae7c213f0359a0b82222735be0124715ca5c076fd7'
                         WHEN 'internal_action_log_receipt_check' THEN '5dda4a971ff9c2ec3e4b17cb832491038a8b513fb648110319698a768b3e1458'
                     END)",
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(|_| failure("release POST schema read failed"))?;
    Ok(expanded
        && retained_attendance_schema(conn).await?
        && release_roles_clean(conn, release_verification_sql()).await?)
}

async fn lock_recovery_ledgers(conn: &mut PgConnection) -> Result<(), RunError> {
    sqlx::raw_sql(
        "SET TRANSACTION ISOLATION LEVEL READ COMMITTED;
         SET LOCAL search_path = pg_catalog, pg_temp;
         SET LOCAL lock_timeout = '2s';
         SET LOCAL statement_timeout = '15s';",
    )
    .execute(&mut *conn)
    .await
    .map_err(|_| failure("release inverse transaction setup failed"))?;
    conn.lock()
        .await
        .map_err(|_| failure("release migration lock unavailable"))?;
    sqlx::raw_sql(
        "LOCK TABLE public._sqlx_migrations, public._two_bot_migrations, public.web_contract_meta
         IN SHARE ROW EXCLUSIVE MODE NOWAIT",
    )
    .execute(conn)
    .await
    .map_err(|_| failure("release inverse ledgers busy or unavailable"))?;
    Ok(())
}

async fn begin_release_readback(
    pool: &PgPool,
) -> Result<sqlx::Transaction<'static, sqlx::Postgres>, RunError> {
    let mut conn = pool
        .acquire()
        .await
        .map_err(|_| failure("release connection unavailable"))?;
    // SQLx holds the advisory lock on the session, including after rollback.
    conn.close_on_drop();
    let mut tx = sqlx::Transaction::begin(conn, None)
        .await
        .map_err(|_| failure("release readback transaction unavailable"))?;
    lock_recovery_ledgers(&mut tx).await?;
    sqlx::raw_sql(
        "LOCK TABLE ONLY public.event_instance_windows, ONLY public.internal_action_log
         IN ACCESS SHARE MODE NOWAIT",
    )
    .execute(&mut *tx)
    .await
    .map_err(|_| failure("release readback schema busy or unavailable"))?;
    Ok(tx)
}

async fn apply_versions(
    conn: &mut PgConnection,
    migrator: &Migrator,
    table: &'static str,
    versions: &[i64],
) -> Result<(), RunError> {
    for migration in migrator
        .iter()
        .filter(|migration| versions.contains(&migration.version))
    {
        if migration.no_tx || migration.migration_type.is_down_migration() {
            return Err(RunError::Refused(
                "release requires transactional up migrations".to_owned(),
            ));
        }
        // SQLx uses savepoints. Only the outer transaction can commit the bundle.
        conn.apply(table, migration)
            .await
            .map_err(|_| failure("release migration failed"))?;
    }
    Ok(())
}

async fn contract_is(conn: &mut PgConnection, version: &str) -> Result<bool, RunError> {
    sqlx::query_scalar(
        "SELECT COALESCE((SELECT contract_version FROM public.web_contract_meta WHERE singleton) = $1, false)",
    )
    .bind(version)
    .fetch_one(conn)
    .await
    .map_err(|_| failure("release contract read failed"))
}

/// Atomically apply the additive expansion on a plan-verified target.
#[doc(hidden)]
pub async fn apply_expansion(
    pool: &PgPool,
    sources: (&Migrator, &Migrator),
    expected: (&[LedgerRow], &[LedgerRow]),
    expected_findings: &Value,
) -> Result<(Vec<LedgerRow>, Vec<LedgerRow>), RunError> {
    let (cutover, store) = sources;
    let mut conn = pool
        .acquire()
        .await
        .map_err(|_| failure("release connection unavailable"))?;
    conn.close_on_drop();
    let mut tx = conn
        .begin()
        .await
        .map_err(|_| failure("release transaction unavailable"))?;
    lock_recovery_ledgers(&mut tx).await?;

    let before = ledgers(&mut tx).await?;
    if before.0 != expected.0
        || before.1 != expected.1
        || reconcile(&before.0, cutover).ok().as_deref() != Some(EXPANSION_CUTOVER.as_slice())
        || reconcile(&before.1, store).ok().as_deref() != Some(EXPANSION_STORE.as_slice())
        || !release_ledger_owner(&mut tx).await?
        || !contract_is(&mut tx, "1.1").await?
    {
        return Err(RunError::Refused(
            "release schema baseline changed".to_owned(),
        ));
    }
    let verification = expansion_verification_sql();
    let findings: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(verification.clone()))
        .fetch_all(&mut *tx)
        .await
        .map_err(|_| failure("release role baseline read failed"))?;
    if &serde_json::json!(findings) != expected_findings {
        return Err(RunError::Refused(
            "release role baseline changed".to_owned(),
        ));
    }

    sqlx::raw_sql("SET LOCAL search_path = public, pg_temp")
        .execute(&mut *tx)
        .await
        .map_err(|_| failure("release search path setup failed"))?;
    apply_versions(
        &mut tx,
        cutover,
        "public._sqlx_migrations",
        &EXPANSION_CUTOVER,
    )
    .await?;
    apply_versions(
        &mut tx,
        store,
        "public._two_bot_migrations",
        &EXPANSION_STORE,
    )
    .await?;
    let (_, contract) = WEB_CONTRACT
        .split_once("-- Voice Seeding contract 1.2 (requires cutover migration 0483).\n")
        .ok_or_else(|| failure("release contract delta unavailable"))?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(contract))
        .execute(&mut *tx)
        .await
        .map_err(|_| failure("release contract delta failed"))?;
    sqlx::raw_sql(EXPANSION_GRANTS)
        .execute(&mut *tx)
        .await
        .map_err(|_| failure("release grants failed"))?;

    sqlx::raw_sql("SET LOCAL search_path = pg_catalog, pg_temp")
        .execute(&mut *tx)
        .await
        .map_err(|_| failure("release verification search path failed"))?;
    let after = ledgers(&mut tx).await?;
    if !reconcile(&after.0, cutover).is_ok_and(|pending| pending.is_empty())
        || !reconcile(&after.1, store).is_ok_and(|pending| pending.is_empty())
        || !contract_is(&mut tx, "1.3").await?
        || !release_roles_clean(&mut tx, verification).await?
    {
        return Err(failure("release schema or role readback refused"));
    }
    tx.commit()
        .await
        .map_err(|_| failure("release commit outcome unknown; reconcile both ledgers and roles"))?;
    Ok(after)
}

/// Confirm the original database state after an interrupted forward attempt.
/// The caller supplies both authenticated pre-apply ledgers and keeps the
/// writer fenced. The production entry point must verify the target first.
#[doc(hidden)]
pub async fn confirm_release_pre(
    pool: &PgPool,
    expected_cutover: &[LedgerRow],
    expected_store: &[LedgerRow],
) -> Result<(), RunError> {
    let cutover = release_migrator(Chain::Cutover)?;
    let store = release_migrator(Chain::Store)?;
    let mut tx = begin_release_readback(pool).await?;
    let (actual_cutover, actual_store) = ledgers(&mut tx).await?;
    if actual_cutover != expected_cutover
        || actual_store != expected_store
        || !reconcile(&actual_cutover, &cutover).is_ok_and(|pending| pending == CUTOVER)
        || !reconcile(&actual_store, &store).is_ok_and(|pending| pending == STORE)
        || !release_ledger_owner(&mut tx).await?
        || !pre_schema(&mut tx, true).await?
    {
        return Err(RunError::Refused("release PRE state unproved".to_owned()));
    }
    tx.rollback()
        .await
        .map_err(|_| failure("release PRE readback failed"))
}

/// Database endpoints that can be proved without a forward receipt.
#[doc(hidden)]
#[derive(Debug, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum InterruptedRelease {
    Pre,
    Retained { attendance_fence_sha256: String },
    Post { attendance_fence_sha256: String },
}

/// Classify both chains and the release schema under the same migration locks.
/// The protected caller authenticates the original plan and stopped writer.
#[doc(hidden)]
pub async fn classify_interrupted_release(
    pool: &PgPool,
    expected_cutover: &[LedgerRow],
    expected_store: &[LedgerRow],
    retained: Option<&str>,
) -> Result<InterruptedRelease, RunError> {
    let cutover = release_migrator(Chain::Cutover)?;
    let store = release_migrator(Chain::Store)?;
    let mut tx = begin_release_readback(pool).await?;
    let (actual_cutover, actual_store) = ledgers(&mut tx).await?;
    let unproved = || RunError::Refused("interrupted release database state unproved".to_owned());
    if !release_ledger_owner(&mut tx).await?
        || !reconcile(expected_cutover, &cutover).is_ok_and(|pending| pending.is_empty())
        || !reconcile(expected_store, &store).is_ok_and(|pending| pending.is_empty())
    {
        return Err(unproved());
    }
    let pre_matches = |actual: &[LedgerRow], expected: &[LedgerRow], pending: &[i64]| {
        actual.iter().eq(expected
            .iter()
            .filter(|row| !pending.contains(&row.version)))
    };
    let pending = cutover_pending(retained.is_some());
    let state = if pre_matches(&actual_cutover, expected_cutover, pending)
        && pre_matches(&actual_store, expected_store, &STORE)
        && pre_schema(&mut tx, retained.is_none()).await?
    {
        match retained {
            Some(fence) if retained_fence(&mut tx).await? == fence => {
                InterruptedRelease::Retained {
                    attendance_fence_sha256: fence.to_owned(),
                }
            }
            Some(_) => return Err(unproved()),
            None => InterruptedRelease::Pre,
        }
    } else if actual_cutover == expected_cutover
        && actual_store == expected_store
        && expanded_schema(&mut tx).await?
    {
        let fence = hex::encode(Sha256::digest(attendance_fence(&mut tx).await?));
        if retained.is_some_and(|expected| expected != fence) {
            return Err(unproved());
        }
        InterruptedRelease::Post {
            attendance_fence_sha256: fence,
        }
    } else {
        return Err(unproved());
    };
    tx.rollback()
        .await
        .map_err(|_| failure("release classification readback failed"))?;
    Ok(state)
}

/// Reverse the exact release bundle on the already verified target. This is
/// the database operation only: the protected caller must authenticate the
/// complete post-apply ledgers, target, and stopped writer's fence epoch.
/// The protected CLI uses `recover_release_schema` to require the stamp.
#[doc(hidden)]
pub async fn undo_release_schema(
    pool: &PgPool,
    expected_cutover: &[LedgerRow],
    expected_store: &[LedgerRow],
) -> Result<(Vec<LedgerRow>, Vec<LedgerRow>), RunError> {
    recover_release_schema(pool, expected_cutover, expected_store, None).await
}

/// Verify the 0475 timestamp before undo, or reconcile a completed inverse.
#[doc(hidden)]
pub async fn recover_release_schema(
    pool: &PgPool,
    expected_cutover: &[LedgerRow],
    expected_store: &[LedgerRow],
    expected_fence: Option<&str>,
) -> Result<(Vec<LedgerRow>, Vec<LedgerRow>), RunError> {
    let cutover = release_migrator(Chain::Cutover)?;
    let store = release_migrator(Chain::Store)?;
    let mut conn = pool
        .acquire()
        .await
        .map_err(|_| failure("release connection unavailable"))?;
    conn.close_on_drop();
    let mut tx = conn
        .begin()
        .await
        .map_err(|_| failure("release inverse transaction unavailable"))?;
    lock_recovery_ledgers(&mut tx).await?;

    let (before_cutover, before_store) = ledgers(&mut tx).await?;
    let migrator: bool = sqlx::query_scalar("SELECT current_user::text = $1")
        .bind(MIGRATOR_ROLE)
        .fetch_one(&mut *tx)
        .await
        .map_err(|_| failure("release inverse role read failed"))?;
    let fence = attendance_fence(&mut tx).await?;
    let retained = |rows: &[LedgerRow], removed: &[i64]| -> Vec<LedgerRow> {
        rows.iter()
            .filter(|row| !removed.contains(&row.version))
            .cloned()
            .collect()
    };
    let expected_restored = (
        retained(expected_cutover, &CUTOVER[1..]),
        retained(expected_store, &STORE),
    );
    if !migrator
        || expected_fence.is_some_and(|expected| expected != hex::encode(Sha256::digest(&fence)))
        || !reconcile(expected_cutover, &cutover).is_ok_and(|pending| pending.is_empty())
        || !reconcile(expected_store, &store).is_ok_and(|pending| pending.is_empty())
    {
        return Err(RunError::Refused(
            "release inverse post-apply evidence changed".to_owned(),
        ));
    }
    if expected_fence.is_some()
        && before_cutover == expected_restored.0
        && before_store == expected_restored.1
    {
        sqlx::raw_sql("LOCK TABLE ONLY public.event_instance_windows IN ACCESS SHARE MODE NOWAIT")
            .execute(&mut *tx)
            .await
            .map_err(|_| failure("release restored attendance table busy or unavailable"))?;
        let restored = legacy_schema(&mut tx, false).await?;
        if restored
            && retained_attendance_schema(&mut tx).await?
            && release_roles_clean(&mut tx, legacy_verifier()).await?
        {
            tx.rollback()
                .await
                .map_err(|_| failure("release restored readback failed"))?;
            return Ok(expected_restored);
        }
        return Err(failure("release restored state refused"));
    }
    if before_cutover != expected_cutover
        || before_store != expected_store
        || !release_roles_clean(&mut tx, release_verification_sql()).await?
    {
        return Err(RunError::Refused(
            "release inverse post-apply evidence changed".to_owned(),
        ));
    }

    sqlx::raw_sql(INVERSE)
        .execute(&mut *tx)
        .await
        .map_err(|_| failure("guarded release inverse refused or failed"))?;
    let after = ledgers(&mut tx).await?;
    if after != expected_restored
        || attendance_fence(&mut tx).await? != fence
        || !retained_attendance_schema(&mut tx).await?
        || !release_roles_clean(&mut tx, legacy_verifier()).await?
    {
        return Err(failure("release inverse readback refused"));
    }
    tx.commit()
        .await
        .map_err(|_| failure("release inverse commit outcome unknown; reconcile both ledgers"))?;
    Ok(after)
}

/// Apply only the pinned expansion, contract delta, and new-object grants.
/// The caller verifies the dispatch, target and plan. This function also
/// checks the ledgers under lock before changing them.
#[doc(hidden)]
pub async fn apply_release_schema(
    pool: &PgPool,
    expected_cutover: &[LedgerRow],
    expected_store: &[LedgerRow],
    retained: Option<&str>,
) -> Result<AppliedRelease, RunError> {
    let cutover = release_migrator(Chain::Cutover)?;
    let store = release_migrator(Chain::Store)?;
    let mut conn = pool
        .acquire()
        .await
        .map_err(|_| failure("release connection unavailable"))?;
    // SQLx uses a session lock. Close on all return paths, including cancellation.
    conn.close_on_drop();
    let mut tx = conn
        .begin()
        .await
        .map_err(|_| failure("release transaction unavailable"))?;
    sqlx::raw_sql(
        "SET LOCAL search_path = public, pg_temp;
         SET LOCAL lock_timeout = '2s';
         SET LOCAL statement_timeout = '15s';",
    )
    .execute(&mut *tx)
    .await
    .map_err(|_| failure("release transaction setup failed"))?;
    tx.lock()
        .await
        .map_err(|_| failure("release migration lock unavailable"))?;
    sqlx::raw_sql(
        "LOCK TABLE public._sqlx_migrations, public._two_bot_migrations,
           public.web_contract_meta IN SHARE ROW EXCLUSIVE MODE NOWAIT;
         LOCK TABLE ONLY public.event_instance_windows IN ACCESS SHARE MODE NOWAIT",
    )
    .execute(&mut *tx)
    .await
    .map_err(|_| failure("release schema tables busy or unavailable"))?;

    let (before_cutover, before_store) = ledgers(&mut tx).await?;
    let pending_cutover = cutover_pending(retained.is_some());
    let eligible: bool = sqlx::query_scalar(
        "SELECT current_user::text = $1
           AND (SELECT pg_get_userbyid(relowner)::text = $1 FROM pg_class
                WHERE oid = 'public._sqlx_migrations'::regclass)
           AND (SELECT pg_get_userbyid(relowner)::text = $1 FROM pg_class
                WHERE oid = 'public._two_bot_migrations'::regclass)
           AND COALESCE((SELECT contract_version FROM public.web_contract_meta WHERE singleton) = '1.0', false)
           AND to_regclass('public.voice_heat_hours') IS NULL
           AND to_regclass('web_v1.voice_heat') IS NULL",
    )
    .bind(MIGRATOR_ROLE)
    .fetch_one(&mut *tx)
    .await
    .map_err(|_| failure("release precondition read failed"))?;
    if !eligible
        || before_cutover != expected_cutover
        || before_store != expected_store
        || reconcile(&before_cutover, &cutover).ok().as_deref() != Some(pending_cutover)
        || reconcile(&before_store, &store).ok().as_deref() != Some(STORE.as_slice())
    {
        return Err(RunError::Refused(
            "release schema baseline changed".to_owned(),
        ));
    }

    if let Some(expected) = retained {
        if retained_fence(&mut tx).await? != expected {
            return Err(failure("release retained attendance timestamp changed"));
        }
    }

    for (migrator, table, versions) in [
        (&cutover, "public._sqlx_migrations", pending_cutover),
        (&store, "public._two_bot_migrations", STORE.as_slice()),
    ] {
        apply_versions(&mut tx, migrator, table, versions).await?;
    }
    let (voice_heat_contract, _) = WEB_CONTRACT
        .split_once("-- Voice heat contract 1.1: trailing 28 complete UTC days; all 168 cells.\n")
        .and_then(|(_, after_heat_marker)| {
            after_heat_marker.split_once("-- Voice Seeding contract 1.2")
        })
        .ok_or_else(|| failure("release contract delta unavailable"))?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(voice_heat_contract))
        .execute(&mut *tx)
        .await
        .map_err(|_| failure("release contract delta failed"))?;
    sqlx::raw_sql(GRANTS)
        .execute(&mut *tx)
        .await
        .map_err(|_| failure("release grants failed"))?;
    let after = ledgers(&mut tx).await?;
    if !release_roles_clean(&mut tx, release_verification_sql()).await?
        || !reconcile(&after.0, &cutover).is_ok_and(|pending| pending.is_empty())
        || !reconcile(&after.1, &store).is_ok_and(|pending| pending.is_empty())
    {
        return Err(failure("release schema or role readback refused"));
    }
    let attendance_fence_sha256 = hex::encode(Sha256::digest(attendance_fence(&mut tx).await?));
    if retained.is_some_and(|expected| expected != attendance_fence_sha256) {
        return Err(failure(
            "release retained attendance timestamp changed during apply",
        ));
    }
    tx.commit()
        .await
        .map_err(|_| failure("release commit outcome unknown; reconcile both ledgers"))?;
    Ok(AppliedRelease {
        cutover: after.0,
        store: after.1,
        attendance_fence_sha256,
    })
}

/// Both ledgers and the 0475 fence from the committed forward transaction.
#[doc(hidden)]
#[derive(Debug)]
pub struct AppliedRelease {
    pub cutover: Vec<LedgerRow>,
    pub store: Vec<LedgerRow>,
    pub attendance_fence_sha256: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expansion_accepts_only_the_complete_pending_bundle() {
        assert!(expansion_pending(&EXPANSION_CUTOVER, &EXPANSION_STORE));
        assert!(!expansion_pending(
            &EXPANSION_CUTOVER[1..],
            &EXPANSION_STORE
        ));
        assert!(!expansion_pending(&EXPANSION_CUTOVER, &[]));
        assert!(!expansion_pending(&EXPANSION_CUTOVER, &[490, 491]));
    }

    #[test]
    fn either_chain_can_require_protected_expansion() {
        assert!(touches_expansion(&[483], &[]));
        assert!(touches_expansion(&[], &[490]));
        assert!(!touches_expansion(&[482], &[478]));
        assert!(!touches_expansion(&[], &[]));
    }

    #[test]
    fn release_source_rejects_later_migration_tails() {
        let cutover = release_migrator(Chain::Cutover).unwrap();
        let store = release_migrator(Chain::Store).unwrap();
        assert!(source_is_release(&cutover, &store));
        let with_later_version = |migrator: &Migrator, chain| {
            let mut migrations: Vec<_> = migrator.iter().cloned().collect();
            let mut late = migrations.last().unwrap().clone();
            late.version = release_limit(chain) + 1;
            migrations.push(late);
            Migrator::with_migrations(migrations)
        };
        assert!(!source_is_release(
            &with_later_version(&cutover, Chain::Cutover),
            &store
        ));
        assert!(!source_is_release(
            &cutover,
            &with_later_version(&store, Chain::Store)
        ));
    }
}
