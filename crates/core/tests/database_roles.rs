//! Scratch database and cluster-unique groups; never touch existing app data.
#![cfg(feature = "db")]

#[path = "support/test_database.rs"]
mod test_database;

use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use std::sync::atomic::{AtomicU64, Ordering};
use two_bot_core::database_roles;
use two_bot_core::member_moderation::{AuditRow, ClaimState, MemberModerationStore, StoreError};
use two_bot_core::member_moderation_store::PgMemberModerationStore;

const MEMBER_GRANTS: &str =
    include_str!("../../cutover/migrations/0114_moderation_member_runtime_grants.sql");
const MEMBER_TABLES: [&str; 5] = [
    "moderation_warnings",
    "moderation_scheduled_unbans",
    "moderation_member_bans",
    "moderation_audit",
    "moderation_idempotency",
];

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

const TEST_URL: &str = "postgres://agent_test:@agent-testdb:5432/agent_test";
const SCHEDULED_INSERT: &str = "INSERT INTO public.scheduled_messages
    (id, guild_id, channel_id, body, next_run_at, created_by, created_at, updated_by, updated_at)
    VALUES ('scheduled-role-probe', 'g', 'c', 'hello', '2026-01-01T00:00:00.000Z',
            'actor', '2026-01-01T00:00:00.000Z', 'actor', '2026-01-01T00:00:00.000Z')";
const SCHEDULED_CLAIM: &str = "WITH due AS (
    SELECT id FROM public.scheduled_messages
     WHERE guild_id = 'g' AND enabled AND next_run_at <= '2026-01-01T00:10:00.000Z'
     ORDER BY next_run_at, id LIMIT 1 FOR UPDATE SKIP LOCKED
    ) UPDATE public.scheduled_messages
       SET next_run_at = '2026-01-01T00:11:00.000Z', claim_token = 'role-claim',
           claimed_at = '2026-01-01T00:10:00.000Z',
           occurrence_nonce = COALESCE(occurrence_nonce, 'role-nonce')
     WHERE guild_id = 'g' AND id IN (SELECT id FROM due)
       AND next_run_at <= '2026-01-01T00:10:00.000Z'
     RETURNING id, body, claim_token, occurrence_nonce";

fn names() -> (String, Vec<String>) {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let sequence = NEXT_DB.fetch_add(1, Ordering::Relaxed);
    let name = format!("dbroles10892_{}_{stamp}_{sequence}", std::process::id());
    let roles = ["m", "b", "w", "r"].map(|suffix| format!("{name}_{suffix}"));
    (name, roles.to_vec())
}

fn isolated(sql: &str, roles: &[String]) -> String {
    sql.replace("two_bot_migrator_ro", &roles[3])
        .replace("two_bot_migrator", &roles[0])
        .replace("two_bot_runtime", &roles[1])
        .replace("two_web_reader", &roles[2])
}

async fn execute(pool: &PgPool, sql: String) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(pool)
        .await?;
    Ok(())
}

const ROLE_MATRIX: &str = include_str!("../../../sql/database_role_matrix.sql");

async fn findings(pool: &PgPool, roles: &[String]) -> Result<Vec<String>, sqlx::Error> {
    findings_for_matrix(pool, roles, ROLE_MATRIX).await
}

async fn findings_for_matrix(
    pool: &PgPool,
    roles: &[String],
    matrix: &str,
) -> Result<Vec<String>, sqlx::Error> {
    let sql = include_str!("../../../sql/verify_database_roles.sql").replace("-- @matrix", matrix);
    let mut tx = pool.begin().await?;
    sqlx::raw_sql("SET TRANSACTION READ ONLY; SET LOCAL search_path = pg_catalog, pg_temp;")
        .execute(&mut *tx)
        .await?;
    let result = sqlx::query_scalar(sqlx::AssertSqlSafe(isolated(&sql, roles)))
        .fetch_all(&mut *tx)
        .await?;
    tx.rollback().await?;
    Ok(result)
}

fn require(condition: bool, message: &str) -> Result<(), sqlx::Error> {
    if condition {
        Ok(())
    } else {
        Err(sqlx::Error::InvalidArgument(message.to_owned()))
    }
}

async fn as_role(pool: &PgPool, role: &str, sql: &str) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("SET LOCAL ROLE {role}; {sql}")))
        .execute(&mut *tx)
        .await?;
    tx.rollback().await?;
    Ok(())
}

async fn denied(pool: &PgPool, role: &str, sql: &str) -> Result<(), sqlx::Error> {
    match as_role(pool, role, sql).await {
        Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("42501") => Ok(()),
        _ => Err(sqlx::Error::InvalidArgument(format!(
            "expected permission denial for {sql}"
        ))),
    }
}

async fn runtime_role_pool(pool: &PgPool, role: &str) -> Result<PgPool, sqlx::Error> {
    let role = role.to_owned();
    PgPoolOptions::new()
        .max_connections(1)
        .after_connect(move |connection, _| {
            let role = role.clone();
            Box::pin(async move {
                sqlx::raw_sql(sqlx::AssertSqlSafe(format!("SET ROLE {role}")))
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect_with((*pool.connect_options()).clone())
        .await
}

async fn admission_as_runtime(pool: &PgPool, role: &str) -> Result<(), sqlx::Error> {
    use two_bot_core::send_admission::{
        AdmissionError, LaneOutcome, PgSendAdmission, SendAdmission, SendCooldown,
    };

    let runtime = runtime_role_pool(pool, role).await?;
    let result = async {
        let error = |error: AdmissionError| sqlx::Error::InvalidArgument(error.to_string());
        let gate = PgSendAdmission::new(runtime.clone(), "offline-database-role-admission")
            .map_err(error)?;
        gate.admit()
            .await
            .map_err(error)?
            .finish(LaneOutcome::Sent)
            .await
            .map_err(error)?;
        gate.admit()
            .await
            .map_err(error)?
            .finish(LaneOutcome::Refused(Some(SendCooldown::Indefinite)))
            .await
            .map_err(error)?;
        gate.extend(SendCooldown::FiniteMs(1))
            .await
            .map_err(error)?;
        require(
            matches!(gate.admit().await, Err(AdmissionError::Blocked)),
            "runtime lost indefinite admission hold",
        )
    }
    .await;
    runtime.close().await;
    result
}

async fn preview_as_runtime(pool: &PgPool, role: &str) -> Result<(), sqlx::Error> {
    use std::time::Duration;
    use tokio::time::Instant;
    use two_bot_core::automod_preview_attempt::PreviewAttemptStore;
    use two_bot_core::automod_preview_audit::{
        preview_audit_id, preview_audit_record, PreviewAuditRow,
    };
    use two_bot_core::automod_preview_store::SqlPreviewStore;

    let runtime = runtime_role_pool(pool, role).await?;
    let result = async {
        let effective_role: String = sqlx::query_scalar("SELECT current_user::text")
            .fetch_one(&runtime)
            .await?;
        require(
            effective_role == role,
            "preview pool did not assume runtime role",
        )?;

        let id = preview_audit_id("roles-probe");
        let new_store = || SqlPreviewStore::new(&runtime, Instant::now() + Duration::from_secs(5));
        let mut writer = new_store();
        require(
            writer.claim_and_read(&id).await?.is_none(),
            "preview id already exists",
        )?;
        let reason = "filter=bad_words;exemption=none;mode=dry_run;len=0_50";
        let record = preview_audit_record("g", "a", "c", "matched", reason.to_owned());
        let created_at = writer
            .insert_and_commit(record, &id, "2026-01-01T00:00:00.123456Z")
            .await?;
        require(
            created_at == "2026-01-01 00:00:00.123456+00",
            "runtime preview insert did not return the receipt time",
        )?;
        require(
            new_store().claim_and_read(&id).await?
                == Some(PreviewAuditRow {
                    outcome: "matched".to_owned(),
                    reason: Some(reason.to_owned()),
                    created_at,
                }),
            "runtime preview replay did not load the committed row",
        )
    }
    .await;
    runtime.close().await;
    result
}

async fn scheduled_runtime_probe(pool: &PgPool, role: &str) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("SET LOCAL ROLE {role}")))
        .execute(&mut *tx)
        .await?;
    sqlx::query(SCHEDULED_INSERT).execute(&mut *tx).await?;
    let body: String = sqlx::query_scalar(
        "SELECT body FROM public.scheduled_messages WHERE id = 'scheduled-role-probe'",
    )
    .fetch_one(&mut *tx)
    .await?;
    require(body == "hello", "runtime scheduled SELECT failed")?;
    let updated = sqlx::query(
        "UPDATE public.scheduled_messages SET body = 'updated' WHERE id = 'scheduled-role-probe'",
    )
    .execute(&mut *tx)
    .await?;
    require(
        updated.rows_affected() == 1,
        "runtime scheduled UPDATE failed",
    )?;
    let claimed: (String, String, Option<String>, Option<String>) =
        sqlx::query_as(SCHEDULED_CLAIM).fetch_one(&mut *tx).await?;
    require(
        claimed
            == (
                "scheduled-role-probe".to_owned(),
                "updated".to_owned(),
                Some("role-claim".to_owned()),
                Some("role-nonce".to_owned()),
            ),
        "runtime did not claim the scheduled occurrence",
    )?;
    let deleted =
        sqlx::query("DELETE FROM public.scheduled_messages WHERE id = 'scheduled-role-probe'")
            .execute(&mut *tx)
            .await?;
    require(
        deleted.rows_affected() == 1,
        "runtime scheduled DELETE failed",
    )?;
    tx.rollback().await?;
    Ok(())
}

/// Every migration path in apply order: the cutover chain, then the store
/// chain that staging applies on top under its own ledger. Both are read from
/// their directories so a new migration is exercised without a hardcoded list.
fn migration_paths() -> Vec<std::path::PathBuf> {
    let mut paths = Vec::new();
    for chain in ["../cutover/migrations", "../store/migrations"] {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(chain);
        let mut entries: Vec<_> = std::fs::read_dir(&dir)
            .expect("migrations directory")
            .map(|entry| entry.expect("migration entry").path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "sql"))
            .collect();
        entries.sort();
        assert!(!entries.is_empty(), "no migrations found in {chain}");
        paths.extend(entries);
    }
    paths
}

/// `migration_paths` with each file's version prefix and contents.
fn migration_files() -> Vec<(i64, String)> {
    let files: Vec<(i64, String)> = migration_paths()
        .iter()
        .map(|path| {
            let name = path
                .file_name()
                .expect("migration file name")
                .to_string_lossy();
            let digits: String = name.chars().take_while(|c| c.is_ascii_digit()).collect();
            let version: i64 = digits.parse().expect("migration version prefix");
            let sql = std::fs::read_to_string(path).expect("read migration");
            (version, sql)
        })
        .collect();
    let mut seen = std::collections::BTreeSet::new();
    for (version, _) in &files {
        assert!(
            seen.insert(*version),
            "migration version {version} is in both chains"
        );
    }
    files
}

async fn exercise(pool: &PgPool, roles: &[String]) -> Result<(), sqlx::Error> {
    let paths = migration_paths();
    assert!(!paths.is_empty(), "no migrations found");
    for path in paths {
        let sql = std::fs::read_to_string(&path).expect("migration file readable");
        execute(pool, isolated(&sql, roles)).await?;
    }
    sqlx::raw_sql("CREATE TABLE public._sqlx_migrations (version bigint PRIMARY KEY);")
        .execute(pool)
        .await?;
    sqlx::raw_sql("CREATE TABLE public._two_bot_migrations (version bigint PRIMARY KEY);")
        .execute(pool)
        .await?;
    sqlx::raw_sql(include_str!("../../../sql/web_v1.sql"))
        .execute(pool)
        .await?;
    require(
        findings(pool, roles)
            .await?
            .iter()
            .filter(|finding| finding.starts_with("missing role:"))
            .count()
            == 4,
        "missing groups were not reported",
    )?;
    execute(pool, isolated(&database_roles::plan(), roles)).await?;
    execute(pool, isolated(&database_roles::plan(), roles)).await?;
    require(
        findings(pool, roles).await?.is_empty(),
        "clean plan drifted",
    )?;
    runtime_login_probes(pool, roles).await?;

    exercise_music_grants(pool, roles).await?;
    exercise_voice_heat_grants(pool, roles).await?;
    denied(pool, &roles[1], "SELECT * FROM web_v1.voice_heat").await?;
    denied(pool, &roles[3], "SELECT * FROM web_v1.voice_heat").await?;

    exercise_member_grants(pool, roles).await?;
    exercise_member_store(pool, &roles[1]).await?;

    // Effective ACLs include PUBLIC/inherited access. Schema denial alone is
    // not proof of no reader sequence or function grant. The CAS sequence is
    // deliberately unowned by a column, so it needs an explicit matrix entry.
    require(
        sqlx::query_scalar::<_, bool>(
            r#"SELECT
                has_sequence_privilege($1::text, 'public.guild_settings_cas_seq', 'USAGE')
                AND has_sequence_privilege($1::text, 'public.guild_settings_cas_seq', 'SELECT')
                AND NOT has_sequence_privilege($1::text, 'public.guild_settings_cas_seq', 'UPDATE')
                AND NOT has_sequence_privilege($2::text, 'public.guild_settings_cas_seq', 'USAGE')
                AND NOT has_sequence_privilege($2::text, 'public.guild_settings_cas_seq', 'SELECT')
                AND NOT has_sequence_privilege($2::text, 'public.guild_settings_cas_seq', 'UPDATE')
                AND NOT has_function_privilege($1::text, 'public.guild_settings_assign_version()', 'EXECUTE')
                AND NOT has_function_privilege($2::text, 'public.guild_settings_assign_version()', 'EXECUTE')
                AND NOT (SELECT prosecdef FROM pg_proc
                    WHERE oid = 'public.guild_settings_assign_version()'::regprocedure)
                AND NOT EXISTS (SELECT FROM pg_depend
                    WHERE classid = 'pg_class'::regclass
                      AND refclassid = 'pg_class'::regclass
                      AND objid = 'public.guild_settings_cas_seq'::regclass
                      AND deptype IN ('a', 'i'))"#,
        )
        .bind(&roles[1])
        .bind(&roles[2])
        .fetch_one(pool)
        .await?,
        "CAS sequence or trigger function privileges differ",
    )?;
    as_role(
        pool,
        &roles[0],
        "CREATE TABLE public.migrator_probe (id int)",
    )
    .await?;
    as_role(pool, &roles[1], "INSERT INTO public.voice_creators (guild_id, channel_id) VALUES ('100', '200'); SELECT * FROM public.voice_creators; UPDATE public.voice_creators SET default_limit = 5 WHERE guild_id = '100'; INSERT INTO public.voice_rooms (guild_id, channel_id, creator_channel_id, owner_id, original_creator_id, name_seed, created_at) VALUES ('100', '500', '200', '300', '300', '7', now()); SELECT * FROM public.voice_rooms; INSERT INTO public.voice_owner_grants (guild_id, channel_id, member_id, revision) VALUES ('100', '500', '300', 'runtime-test-revision'); SELECT * FROM public.voice_owner_grants; INSERT INTO public.voice_join_grants (guild_id, room_channel_id, member_id) VALUES ('100', '500', '301'); SELECT * FROM public.voice_join_grants; DELETE FROM public.voice_join_grants WHERE guild_id = '100'; UPDATE public.voice_owner_grants SET pending = FALSE WHERE guild_id = '100'; DELETE FROM public.voice_owner_grants WHERE guild_id = '100'; UPDATE public.voice_rooms SET owner_id = '301' WHERE guild_id = '100'; INSERT INTO public.voice_text_companions (guild_id, room_channel_id, text_channel_id, text_channels, created_at) VALUES ('100', '500', '600', TRUE, now()); SELECT * FROM public.voice_text_companions; INSERT INTO public.voice_access_controls (guild_id) VALUES ('100'); SELECT * FROM public.voice_access_controls; UPDATE public.voice_access_controls SET room_creation_enabled = FALSE WHERE guild_id = '100'; INSERT INTO public.voice_logging_settings (guild_id) VALUES ('100'); SELECT * FROM public.voice_logging_settings; UPDATE public.voice_logging_settings SET detail_level = 'full' WHERE guild_id = '100'; DELETE FROM public.voice_logging_settings WHERE guild_id = '100'; DELETE FROM public.voice_access_controls WHERE guild_id = '100'; DELETE FROM public.voice_text_companions WHERE guild_id = '100'; DELETE FROM public.voice_rooms WHERE guild_id = '100'; DELETE FROM public.voice_creators WHERE guild_id = '100'; INSERT INTO public.voice_vote_kick_audit (guild_id, vote_id, event, room_id, initiator_id, target_id, outcome, occurred_at) VALUES ('100', '700', 'vote_started', '500', '301', '303', 'started', now()); SELECT * FROM public.voice_vote_kick_audit; DELETE FROM public.voice_vote_kick_audit WHERE guild_id = '100'").await?;
    denied(pool, &roles[2], "SELECT * FROM public.voice_creators").await?;
    denied(pool, &roles[2], "SELECT * FROM public.voice_rooms").await?;
    denied(pool, &roles[2], "SELECT * FROM public.voice_owner_grants").await?;
    denied(pool, &roles[2], "SELECT * FROM public.voice_join_grants").await?;
    denied(
        pool,
        &roles[2],
        "SELECT * FROM public.voice_vote_kick_audit",
    )
    .await?;
    denied(
        pool,
        &roles[2],
        "SELECT * FROM public.voice_text_companions",
    )
    .await?;
    denied(
        pool,
        &roles[2],
        "SELECT * FROM public.voice_access_controls",
    )
    .await?;
    denied(
        pool,
        &roles[2],
        "SELECT * FROM public.voice_logging_settings",
    )
    .await?;
    as_role(
        pool,
        &roles[1],
        r#"SELECT * FROM public.members;
        SELECT nextval('public.guild_settings_cas_seq');
        SELECT last_value FROM public.guild_settings_cas_seq;
        DO $cas$
        DECLARE
            inserted bigint;
            updated bigint;
        BEGIN
            INSERT INTO public.guild_settings (guild_id, key, value, updated_by, cas_version)
                VALUES ('test', 'test', '1', 'test', 42) RETURNING cas_version INTO inserted;
            IF inserted IS NULL OR inserted >= 0 THEN
                RAISE EXCEPTION 'insert did not allocate a CAS token';
            END IF;
            UPDATE public.guild_settings SET value = '2', cas_version = inserted
                WHERE guild_id = 'test' AND key = 'test' RETURNING cas_version INTO updated;
            IF updated IS NULL OR updated >= inserted THEN
                RAISE EXCEPTION 'update did not advance the CAS token';
            END IF;
            DELETE FROM public.guild_settings WHERE guild_id = 'test' AND key = 'test';
        END;
        $cas$;"#,
    )
    .await?;
    as_role(pool, &roles[1], "INSERT INTO public.moderation_idempotency (guild_id, idempotency_key, action, request_hash, state, claimed_at) VALUES ('channel-role-probe', 'key', 'slowmode', 'hash', 'in_flight', now()); INSERT INTO public.moderation_channel_executions (guild_id, channel_id, idempotency_key, claim_token) SELECT guild_id, 'channel', idempotency_key, claim_token FROM public.moderation_idempotency WHERE guild_id = 'channel-role-probe'; SELECT * FROM public.moderation_channel_executions; UPDATE public.moderation_channel_executions SET channel_id = 'other' WHERE guild_id = 'channel-role-probe'; DELETE FROM public.moderation_channel_executions WHERE guild_id = 'channel-role-probe'").await?;
    as_role(pool, &roles[1], "SELECT * FROM public.gateway_onboarding_jobs; INSERT INTO public.gateway_onboarding_jobs (guild_id, shard_id, session_id, seq, occurred_at_ms) VALUES ('roles', 0, 'roles', 1, 0); UPDATE public.gateway_onboarding_jobs SET state = 'running', attempts = attempts + 1 WHERE guild_id = 'roles'; DELETE FROM public.gateway_onboarding_jobs WHERE guild_id = 'roles'").await?;
    as_role(pool, &roles[1], "SELECT * FROM public.self_role_audit; INSERT INTO public.self_role_audit (event_id, guild_id, panel_id, member_id, source_id, source, operation, outcome, added_role_ids, removed_role_ids, created_at) VALUES ('roles-probe', 'g', 'p', 'm', 's', 'button', 'add', 'processing', '[]', '[]', '2026-01-01T00:00:00Z'); UPDATE public.self_role_audit SET reason = 'probe' WHERE event_id = 'roles-probe'; DELETE FROM public.self_role_audit WHERE event_id = 'roles-probe'").await?;
    as_role(pool, &roles[1], "SELECT * FROM public.self_role_panel_claims; INSERT INTO public.self_role_panel_claims (guild_id, member_id, panel_id, claim_token, claim_generation, processing_expires_at) VALUES ('g', 'm', 'p', 'tok', 1, now() + interval '1 minute'); UPDATE public.self_role_panel_claims SET latest_option_key = 'probe' WHERE guild_id = 'g' AND member_id = 'm' AND panel_id = 'p'; DELETE FROM public.self_role_panel_claims WHERE guild_id = 'g' AND member_id = 'm' AND panel_id = 'p'").await?;
    as_role(pool, &roles[1], "SELECT * FROM public.self_role_exchanges; INSERT INTO public.self_role_audit (event_id, guild_id, panel_id, member_id, source_id, source, operation, outcome, added_role_ids, removed_role_ids, created_at) VALUES ('exchange-roles-probe', 'g', 'p', 'm', 's', 'button', 'add', 'processing', '[]', '[]', '2026-01-01T00:00:00Z'); INSERT INTO public.self_role_exchanges (exchange_id,event_id,origin_generation,role_id,adding,compensating) VALUES ('exchange-roles-probe','exchange-roles-probe',1,'101',true,false); UPDATE public.self_role_exchanges SET disposition='no_send',completed_at=clock_timestamp() WHERE exchange_id='exchange-roles-probe'; DELETE FROM public.self_role_exchanges WHERE exchange_id='exchange-roles-probe'; DELETE FROM public.self_role_audit WHERE event_id='exchange-roles-probe'").await?;
    as_role(pool, &roles[1], "INSERT INTO public.self_role_audit (event_id, guild_id, panel_id, member_id, source_id, source, operation, outcome, added_role_ids, removed_role_ids, created_at) VALUES ('baseline-roles-probe', 'g', 'p', 'm', 's', 'button', 'add', 'processing', '[]', '[]', '2026-01-01T00:00:00Z'); INSERT INTO public.self_role_exchange_baselines (event_id) VALUES ('baseline-roles-probe'); SELECT * FROM public.self_role_exchange_baselines; UPDATE public.self_role_exchange_baselines SET legacy_pending=true WHERE event_id='baseline-roles-probe'; DELETE FROM public.self_role_exchange_baselines WHERE event_id='baseline-roles-probe'; DELETE FROM public.self_role_audit WHERE event_id='baseline-roles-probe'").await?;
    scheduled_runtime_probe(pool, &roles[1]).await?;
    as_role(pool, &roles[1], "INSERT INTO public.tickets (id, guild_id, channel_id, opener_id, status, created_at) VALUES ('ticket-probe', 'g', 'c', 'm', 'open', '2026-01-01T00:00:00Z'); SELECT * FROM public.tickets; UPDATE public.tickets SET claimed_by = 'staff' WHERE id = 'ticket-probe'; INSERT INTO public.ticket_transcripts (ticket_id, guild_id, channel_id, opener_id, claimed_by, content, message_count, created_at, purge_after) VALUES ('ticket-probe', 'g', 'c', 'm', 'staff', 'probe', 1, '2026-01-01T00:00:00Z', '2026-04-01T00:00:00Z'); SELECT * FROM public.ticket_transcripts; UPDATE public.ticket_transcripts SET content = 'updated probe' WHERE ticket_id = 'ticket-probe'; DELETE FROM public.ticket_transcripts WHERE ticket_id = 'ticket-probe'; DELETE FROM public.tickets WHERE id = 'ticket-probe'").await?;
    automod_runtime_role_regression(pool, roles).await?;
    preview_as_runtime(pool, &roles[1]).await?;
    role_matrix_b2_regression(pool, roles).await?;
    for view in [
        "contract_meta",
        "live_counts",
        "rank_counts",
        "rank_ladder",
        "members",
        "member_milestones",
        "upcoming_events",
        "next_event",
        "funnel_daily",
        "funnel_by_source",
        "voice_heat",
    ] {
        as_role(pool, &roles[2], &format!("SELECT * FROM web_v1.{view}")).await?;
    }
    for view in POST_HEAT_VIEWS {
        let query = format!("SELECT * FROM web_v1.{view}");
        as_role(pool, &roles[2], &query).await?;
        denied(pool, &roles[1], &query).await?;
        denied(pool, &roles[3], &query).await?;
    }
    for table in ["game_activity_guild_aggregates", "event_store"] {
        denied(pool, &roles[2], &format!("SELECT * FROM public.{table}")).await?;
    }
    admission_as_runtime(pool, &roles[1]).await?;
    as_role(
        pool,
        &roles[1],
        "INSERT INTO public.voice_create_reservations (id, guild_id, user_id, created_at) \
         VALUES ('role-probe', '1', '2', now()); \
         SELECT id FROM public.voice_create_reservations WHERE id = 'role-probe'; \
         UPDATE public.voice_create_reservations SET channel_id = '3', settled_at = now() \
         WHERE id = 'role-probe'",
    )
    .await?;
    as_role(
        pool,
        &roles[1],
        "INSERT INTO public.live_sequence_watermarks (guild_id, seq) VALUES ('42', 1); \
         SELECT seq FROM public.live_sequence_watermarks WHERE guild_id = '42'; \
         UPDATE public.live_sequence_watermarks SET seq = 2 WHERE guild_id = '42'",
    )
    .await?;
    as_role(
        pool,
        &roles[1],
        "INSERT INTO public.event_social_deliveries (event_key, body)
         VALUES ('01H00000000000000000000000', 'published');
         SELECT body FROM public.event_social_deliveries;
         UPDATE public.event_social_deliveries SET body = NULL",
    )
    .await?;
    for sql in [
        "DELETE FROM public.event_social_deliveries",
        "TRUNCATE public.event_social_deliveries",
        "DELETE FROM public.discord_send_admission",
        "TRUNCATE public.discord_send_admission",
        "DELETE FROM public.voice_create_reservations",
        "TRUNCATE public.voice_create_reservations",
        "INSERT INTO public.backfill_history_messages VALUES ('1','2','3',now())",
        "UPDATE public.backfill_history_messages SET author_id = '4'",
        "DELETE FROM public.live_sequence_watermarks",
        "TRUNCATE public.live_sequence_watermarks",
        "CREATE TABLE public.runtime_probe (id int)",
        "CREATE SCHEMA runtime_probe",
        "CREATE TEMP TABLE runtime_probe (id int)",
        "ALTER TABLE public.members ADD COLUMN forbidden int",
        "TRUNCATE public.members",
        "ALTER TABLE public.tickets ADD COLUMN forbidden int",
        "TRUNCATE public.tickets",
        "ALTER TABLE public.ticket_transcripts ADD COLUMN forbidden int",
        "TRUNCATE public.ticket_transcripts",
        "SELECT * FROM public._sqlx_migrations",
        "SELECT setval('public.guild_settings_cas_seq', -1)",
        "SELECT public.guild_settings_assign_version()",
    ] {
        denied(pool, &roles[1], sql).await?;
    }
    for sql in [
        "SELECT * FROM public.discord_send_admission",
        "INSERT INTO public.discord_send_admission (token_key) VALUES ('offline')",
        "UPDATE public.discord_send_admission SET in_flight = FALSE",
        "DELETE FROM public.discord_send_admission",
        "SELECT * FROM public.live_sequence_watermarks",
        "SELECT * FROM public.event_social_deliveries",
        "SELECT * FROM public.voice_create_reservations",
        "INSERT INTO public.voice_create_reservations (id, guild_id, user_id, created_at) VALUES ('reader', '1', '2', now())",
        "SELECT * FROM public.members",
        "SELECT * FROM public.gateway_onboarding_jobs",
        "INSERT INTO public.gateway_onboarding_jobs (guild_id, shard_id, session_id, seq, occurred_at_ms) VALUES ('reader', 0, 'reader', 1, 0)",
        "SELECT nextval('public.gateway_onboarding_jobs_id_seq')",
        "INSERT INTO public.members (member_id) VALUES ('test')",
        "SELECT * FROM public.self_role_audit",
        "SELECT * FROM public.self_role_panel_claims",
        "SELECT * FROM public.moderation_channel_executions",
        "SELECT * FROM public.self_role_exchanges",
        "SELECT * FROM public.self_role_exchange_baselines",
        "SELECT * FROM public.scheduled_messages",
        SCHEDULED_INSERT,
        "UPDATE public.scheduled_messages SET body = 'reader' WHERE id = 'scheduled-role-probe'",
        "DELETE FROM public.scheduled_messages WHERE id = 'scheduled-role-probe'",
        SCHEDULED_CLAIM,
        "SELECT * FROM public.tickets",
        "INSERT INTO public.tickets (id, guild_id, channel_id, opener_id, status, created_at) VALUES ('reader-probe', 'g', 'c', 'm', 'open', '2026-01-01T00:00:00Z')",
        "SELECT * FROM public.ticket_transcripts",
        "INSERT INTO public.ticket_transcripts (ticket_id, guild_id, channel_id, opener_id, content, message_count, created_at, purge_after) VALUES ('reader-probe', 'g', 'c', 'm', 'probe', 1, '2026-01-01T00:00:00Z', '2026-04-01T00:00:00Z')",
        "CREATE TABLE web_v1.reader_probe (id int)",
        "SELECT nextval('public.guild_settings_version_seq')",
        "SELECT nextval('public.guild_settings_cas_seq')",
        "SELECT last_value FROM public.guild_settings_cas_seq",
        "SELECT setval('public.guild_settings_cas_seq', -1)",
        "SELECT public.guild_settings_assign_version()",
    ] {
        denied(pool, &roles[2], sql).await?;
    }

    migrator_ro_probes(pool, roles).await?;

    let (migrator, runtime, reader, ro) = (&roles[0], &roles[1], &roles[2], &roles[3]);
    for (change, restore) in [
        (format!("REVOKE DELETE ON public.voice_heat_hours FROM {runtime}"),
         format!("GRANT DELETE ON public.voice_heat_hours TO {runtime}")),
        (format!("GRANT UPDATE ON public.voice_heat_hours TO {runtime}"),
         format!("REVOKE UPDATE ON public.voice_heat_hours FROM {runtime}")),
        (format!("GRANT SELECT ON public.voice_heat_hours TO {runtime} WITH GRANT OPTION"),
         format!("REVOKE GRANT OPTION FOR SELECT ON public.voice_heat_hours FROM {runtime}")),
        ("GRANT SELECT ON public.voice_heat_hours TO PUBLIC".to_owned(),
         "REVOKE SELECT ON public.voice_heat_hours FROM PUBLIC".to_owned()),
        (format!("REVOKE SELECT ON public.discord_send_admission FROM {runtime}"),
         format!("GRANT SELECT ON public.discord_send_admission TO {runtime}")),
        (format!("REVOKE INSERT ON public.discord_send_admission FROM {runtime}"),
         format!("GRANT INSERT ON public.discord_send_admission TO {runtime}")),
        (format!("REVOKE UPDATE ON public.discord_send_admission FROM {runtime}"),
         format!("GRANT UPDATE ON public.discord_send_admission TO {runtime}")),
        (format!("GRANT DELETE ON public.discord_send_admission TO {runtime}"),
         format!("REVOKE DELETE ON public.discord_send_admission FROM {runtime}")),
        (format!("GRANT DELETE ON public.voice_create_reservations TO {runtime}"),
         format!("REVOKE DELETE ON public.voice_create_reservations FROM {runtime}")),
        ("GRANT SELECT ON public.voice_create_reservations TO PUBLIC".to_owned(),
         "REVOKE SELECT ON public.voice_create_reservations FROM PUBLIC".to_owned()),
        (format!("GRANT TRUNCATE ON public.discord_send_admission TO {runtime}"),
         format!("REVOKE TRUNCATE ON public.discord_send_admission FROM {runtime}")),
        ("GRANT SELECT ON public.discord_send_admission TO PUBLIC".to_owned(),
         "REVOKE SELECT ON public.discord_send_admission FROM PUBLIC".to_owned()),
        ("GRANT SELECT (member_id) ON public.members TO PUBLIC".to_owned(),
         "REVOKE SELECT (member_id) ON public.members FROM PUBLIC".to_owned()),
        (format!("GRANT CREATE ON SCHEMA public TO {runtime}"),
         format!("REVOKE CREATE ON SCHEMA public FROM {runtime}")),
        (format!("GRANT {migrator} TO {reader}"), format!("REVOKE {migrator} FROM {reader}")),
        (format!("REVOKE SELECT ON public.gateway_onboarding_jobs FROM {runtime}"),
         format!("GRANT SELECT ON public.gateway_onboarding_jobs TO {runtime}")),
        (format!("REVOKE SELECT ON web_v1.members FROM {reader}"),
         format!("GRANT SELECT ON web_v1.members TO {reader}")),
        (format!("REVOKE UPDATE ON public.tickets FROM {runtime}"),
         format!("GRANT UPDATE ON public.tickets TO {runtime}")),
        (format!("REVOKE DELETE ON public.ticket_transcripts FROM {runtime}"),
         format!("GRANT DELETE ON public.ticket_transcripts TO {runtime}")),
        (format!("GRANT SELECT ON public.tickets TO {reader}"),
         format!("REVOKE SELECT ON public.tickets FROM {reader}")),
        (format!("GRANT SELECT ON public.ticket_transcripts TO {reader}"),
         format!("REVOKE SELECT ON public.ticket_transcripts FROM {reader}")),
        (format!("ALTER DEFAULT PRIVILEGES FOR ROLE {migrator} GRANT SELECT ON TABLES TO {reader}"),
         format!("ALTER DEFAULT PRIVILEGES FOR ROLE {migrator} REVOKE SELECT ON TABLES FROM {reader}")),
        (format!("GRANT SELECT ON web_v1.members TO {reader} WITH GRANT OPTION"),
         format!("REVOKE GRANT OPTION FOR SELECT ON web_v1.members FROM {reader}")),
        (format!("ALTER ROLE {runtime} BYPASSRLS"), format!("ALTER ROLE {runtime} NOBYPASSRLS")),
        (format!("GRANT UPDATE ON SEQUENCE public.guild_settings_version_seq TO {runtime}"),
         format!("REVOKE UPDATE ON SEQUENCE public.guild_settings_version_seq FROM {runtime}")),
        ("GRANT EXECUTE ON FUNCTION public.guild_settings_advance_revision() TO PUBLIC".to_owned(),
         "REVOKE EXECUTE ON FUNCTION public.guild_settings_advance_revision() FROM PUBLIC".to_owned()),
        (format!("GRANT SELECT (member_id) ON web_v1.members TO {reader} WITH GRANT OPTION"),
         format!("REVOKE SELECT (member_id) ON web_v1.members FROM {reader}")),
        (format!("REVOKE SELECT ON public.feed_relays FROM {runtime}"),
         format!("GRANT SELECT ON public.feed_relays TO {runtime}")),
        (format!("GRANT SELECT ON public.member_erasure_audit TO {runtime}"),
         format!("REVOKE SELECT ON public.member_erasure_audit FROM {runtime}")),
        (format!("GRANT SELECT ON public.invite_campaigns TO {reader}"),
         format!("REVOKE SELECT ON public.invite_campaigns FROM {reader}")),
        (format!("REVOKE SELECT ON public.member_erasure_audit FROM {migrator}"),
         format!("GRANT SELECT ON public.member_erasure_audit TO {migrator}")),
        (format!("GRANT INSERT ON public.members TO {ro}"),
         format!("REVOKE INSERT ON public.members FROM {ro}")),
        (format!("GRANT SELECT ON public.invite_campaigns TO {ro}"),
         format!("REVOKE SELECT ON public.invite_campaigns FROM {ro}")),
        (format!("GRANT USAGE, SELECT ON SEQUENCE public.guild_settings_cas_seq TO {ro}"),
         format!("REVOKE ALL ON SEQUENCE public.guild_settings_cas_seq FROM {ro}")),
        (format!("REVOKE SELECT ON public._sqlx_migrations FROM {ro}"),
         format!("GRANT SELECT ON public._sqlx_migrations TO {ro}")),
        (format!("REVOKE SELECT ON public.members FROM {ro}"),
         format!("GRANT SELECT ON public.members TO {ro}")),
        (format!("GRANT {migrator} TO {ro}"), format!("REVOKE {migrator} FROM {ro}")),
        (format!("GRANT SELECT ON public.retention_alerts TO {ro}"),
         format!("REVOKE SELECT ON public.retention_alerts FROM {ro}")),
        (format!("GRANT SELECT (removal_id) ON public.retention_purge_checks TO {ro}"),
         format!("REVOKE SELECT (removal_id) ON public.retention_purge_checks FROM {ro}")),
        ("GRANT SELECT ON public.retention_purge_checks TO PUBLIC".to_owned(),
         "REVOKE SELECT ON public.retention_purge_checks FROM PUBLIC".to_owned()),
        (format!("GRANT {runtime} TO {ro}"), format!("REVOKE {runtime} FROM {ro}")),
        (format!("REVOKE UPDATE ON public.retention_alerts FROM {runtime}"),
         format!("GRANT UPDATE ON public.retention_alerts TO {runtime}")),
        (format!("REVOKE DELETE ON public.retention_purge_checks FROM {runtime}"),
         format!("GRANT DELETE ON public.retention_purge_checks TO {runtime}")),
    ] {
        execute(pool, change.clone()).await?;
        require(!findings(pool, roles).await?.is_empty(), &format!("missed drift: {change}"))?;
        execute(pool, restore).await?;
        require(findings(pool, roles).await?.is_empty(), "restored drift remained")?;
    }
    verifier_gap_regressions(pool, roles).await?;
    require(
        findings(pool, roles).await?.is_empty(),
        "restored matrix drifted",
    )?;
    sqlx::raw_sql(
        "DROP VIEW web_v1.voice_seeding_leaderboard, web_v1.member_voice_seeding,
                   web_v1.voice_seeding_guild_summary, web_v1.guild_game_activity,
                   web_v1.leaderboard_hidden_members, web_v1.leaderboard_visibility,
                   web_v1.leaderboard_hide_revision;
         UPDATE web_contract_meta SET contract_version = '1.1' WHERE singleton;",
    )
    .execute(pool)
    .await?;
    exercise_voice_heat_backout(pool, roles).await
}

const POST_HEAT_VIEWS: [&str; 7] = [
    "member_voice_seeding",
    "voice_seeding_leaderboard",
    "voice_seeding_guild_summary",
    "guild_game_activity",
    "leaderboard_hidden_members",
    "leaderboard_visibility",
    "leaderboard_hide_revision",
];

async fn exercise_music_grants(pool: &PgPool, roles: &[String]) -> Result<(), sqlx::Error> {
    as_role(
        pool,
        &roles[1],
        "LOCK TABLE public.music_favorites, public.music_member_erasure_fences,
             public.music_member_settings IN SHARE ROW EXCLUSIVE MODE;
         INSERT INTO public.music_favorites (guild_id, member_user_id, recording_mbid)
             VALUES ('1', '2', '5acdcf55-7a17-4ade-af91-5c0ef50511a2') RETURNING id;
         INSERT INTO public.music_member_settings (guild_id, member_user_id)
             VALUES ('1', '2') RETURNING show_name;
         INSERT INTO public.music_member_erasure_fences (guild_id, member_key, fenced_at)
             VALUES ('1', sha256('1:2'::bytea), clock_timestamp());
         UPDATE public.music_member_erasure_fences SET fenced_at = clock_timestamp();
         DELETE FROM public.music_favorites;
         DELETE FROM public.music_member_settings;",
    )
    .await?;
    for table in [
        "music_favorites",
        "music_member_erasure_fences",
        "music_member_settings",
    ] {
        let select = format!("SELECT * FROM public.{table}");
        denied(pool, &roles[2], &select).await?;
        as_role(pool, &roles[3], &select).await?;
        denied(pool, &roles[3], &format!("DELETE FROM public.{table}")).await?;
        let revoke = format!("REVOKE DELETE ON public.{table} FROM {}", roles[1]);
        let findings = transactional_drift(pool, roles, &revoke).await?;
        require(
            findings.contains(&format!(
                "missing table privilege: {}/public.{table}/DELETE",
                roles[1]
            )),
            "verifier missed revoked music DELETE privilege",
        )?;
    }
    Ok(())
}

async fn exercise_voice_heat_backout(pool: &PgPool, roles: &[String]) -> Result<(), sqlx::Error> {
    let prior = ROLE_MATRIX
        .lines()
        .filter(|row| {
            !POST_HEAT_VIEWS
                .into_iter()
                .chain(["voice_heat"])
                .any(|view| row.contains(&format!("('web_v1', '{view}', 'view')")))
        })
        .collect::<Vec<_>>()
        .join("\n");
    let drift = findings_for_matrix(pool, roles, &prior).await?;
    let heat_select = |row: &String| row.ends_with("/web_v1.voice_heat/SELECT");
    require(
        drift.iter().any(heat_select),
        "pre-heat verifier missed heat grant",
    )?;
    let readback = || {
        sqlx::query_as::<_, (String, Vec<String>)>(
            "SELECT contract_version, ARRAY(SELECT h::text FROM public.voice_heat_hours h
             ORDER BY hour_start_utc) FROM web_v1.contract_meta",
        )
        .fetch_one(pool)
    };
    let (version, before) = readback().await?;
    require(version == "1.1" && !before.is_empty(), "no 1.1 fixture")?;
    let backout = include_str!("../../../sql/voice_heat_staging_backout.sql");
    execute(pool, isolated(backout, roles)).await?;
    let drift = findings_for_matrix(pool, roles, &prior).await?;
    require(drift.is_empty(), &format!("pre-heat role drift: {drift:?}"))?;
    let (version, after) = readback().await?;
    require(version == "1.0", "backout did not restore 1.0")?;
    require(before == after, "backout changed persisted heat rows")
}

async fn exercise_voice_heat_grants(pool: &PgPool, roles: &[String]) -> Result<(), sqlx::Error> {
    use time::{Duration, OffsetDateTime};
    use two_bot_core::{
        voice_heat::{truncate_to_hour, Accumulator},
        voice_heat_store::flush_hour_buckets,
    };

    as_role(pool, &roles[0], "TRUNCATE public.voice_heat_hours").await?;
    for role in &roles[2..] {
        denied(pool, role, "SELECT * FROM public.voice_heat_hours").await?;
    }
    denied(
        pool,
        &roles[1],
        "UPDATE public.voice_heat_hours SET occupancy_sum = 1",
    )
    .await?;
    denied(pool, &roles[1], "TRUNCATE public.voice_heat_hours").await?;

    let runtime = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(
            pool.connect_options()
                .as_ref()
                .clone()
                .options([("role", roles[1].as_str())]),
        )
        .await?;
    let result = async {
        let active_role: String = sqlx::query_scalar("SELECT current_user::text")
            .fetch_one(&runtime)
            .await?;
        require(active_role == roles[1], "voice heat writer used the wrong role")?;

        let now = OffsetDateTime::now_utc();
        let start = truncate_to_hour(now) - Duration::hours(1);
        let expired = start - Duration::days(36);
        sqlx::query("INSERT INTO public.voice_heat_hours (hour_start_utc) VALUES ($1)")
            .bind(expired)
            .execute(&runtime)
            .await?;

        let mut sampler = Accumulator::default();
        sampler.record(start, 7);
        sampler.record(expired, 9);
        let flush_error = |error| sqlx::Error::InvalidArgument(format!("runtime flush: {error}"));
        let written = flush_hour_buckets(&runtime, &sampler.completed(now))
            .await
            .map_err(flush_error)?;
        require(written == 1, "runtime did not insert only the fresh bucket")?;

        sampler.record(start + Duration::minutes(5), 11);
        let replay = flush_hour_buckets(&runtime, &sampler.completed(now))
            .await
            .map_err(flush_error)?;
        require(replay == 0, "runtime replay inserted the bucket again")?;
        let rows = sqlx::query_as::<_, (OffsetDateTime, i32, i64, Option<OffsetDateTime>)>(
            "SELECT hour_start_utc, samples, occupancy_sum, last_observed_at FROM public.voice_heat_hours",
        )
        .fetch_all(&runtime)
        .await?;
        require(
            rows == [(start, 1, 7, Some(start))],
            "runtime failed to expire old heat or changed the replayed row",
        )
    }
    .await;
    runtime.close().await;
    result
}

async fn exercise_member_grants(pool: &PgPool, roles: &[String]) -> Result<(), sqlx::Error> {
    let (migrator, runtime, reader) = (&roles[0], &roles[1], &roles[2]);
    for table in MEMBER_TABLES {
        execute(pool, format!("REVOKE ALL ON public.{table} FROM {runtime}")).await?;
    }
    execute(
        pool,
        format!(
            "REVOKE ALL ON SEQUENCE public.moderation_member_bans_generation_seq FROM {runtime}"
        ),
    )
    .await?;
    require(
        !findings(pool, roles).await?.is_empty(),
        "missing member grants were not reported",
    )?;
    for _ in 0..2 {
        let mut tx = pool.begin().await?;
        let sql = format!(
            "SET LOCAL ROLE {migrator}; {}",
            isolated(MEMBER_GRANTS, roles)
        );
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        require(
            findings(pool, roles).await?.is_empty(),
            "member grant migration drifted",
        )?;
    }
    as_role(pool, runtime, "SELECT nextval('public.moderation_member_bans_generation_seq'); SELECT last_value FROM public.moderation_member_bans_generation_seq").await?;
    for table in MEMBER_TABLES {
        denied(
            pool,
            runtime,
            &format!("ALTER TABLE public.{table} ADD COLUMN forbidden int"),
        )
        .await?;
        denied(pool, runtime, &format!("TRUNCATE public.{table}")).await?;
        denied(pool, runtime, &format!("DROP TABLE public.{table}")).await?;
        denied(pool, reader, &format!("SELECT * FROM public.{table}")).await?;
    }
    for sql in [
        "SELECT setval('public.moderation_member_bans_generation_seq', 1)",
        "ALTER SEQUENCE public.moderation_member_bans_generation_seq RESTART WITH 1",
        "SELECT * FROM public._sqlx_migrations",
    ] {
        denied(pool, runtime, sql).await?;
    }
    for sql in [
        "SELECT nextval('public.moderation_member_bans_generation_seq')",
        "SELECT last_value FROM public.moderation_member_bans_generation_seq",
        "SELECT setval('public.moderation_member_bans_generation_seq', 1)",
    ] {
        denied(pool, reader, sql).await?;
    }
    denied(pool, runtime, &format!("GRANT {migrator} TO {reader}")).await?;
    denied(
        pool,
        runtime,
        &format!(
            "ALTER DEFAULT PRIVILEGES FOR ROLE {migrator} GRANT SELECT ON TABLES TO {runtime}"
        ),
    )
    .await?;
    // PostgreSQL may warn and no-op, rather than error, when GRANT lacks a
    // grant option. Check the effective result inside the same transaction.
    let mut tx = pool.begin().await?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "SET LOCAL ROLE {runtime}; GRANT SELECT ON public.moderation_warnings TO {reader}; GRANT USAGE ON SEQUENCE public.moderation_member_bans_generation_seq TO {reader}"
    ))).execute(&mut *tx).await?;
    let cannot_delegate: bool = sqlx::query_scalar(
        "SELECT NOT has_table_privilege($1::text, 'public.moderation_warnings', 'SELECT')
         AND NOT has_sequence_privilege($1::text, 'public.moderation_member_bans_generation_seq', 'USAGE')",
    ).bind(reader).fetch_one(&mut *tx).await?;
    tx.rollback().await?;
    require(cannot_delegate, "runtime delegated member privileges")?;
    for (change, expected) in [
        (format!("REVOKE SELECT ON public.moderation_warnings FROM {runtime}"), "missing table privilege:"),
        (format!("GRANT SELECT ON public.moderation_member_bans TO {runtime} WITH GRANT OPTION"), "unexpected grant option:"),
        (format!("ALTER SEQUENCE public.moderation_member_bans_generation_seq OWNED BY NONE; REVOKE USAGE ON SEQUENCE public.moderation_member_bans_generation_seq FROM {runtime}"), "sequence privilege differs:"),
        (format!("GRANT UPDATE ON SEQUENCE public.moderation_member_bans_generation_seq TO {runtime}"), "sequence privilege differs:"),
        (format!("GRANT USAGE, SELECT ON SEQUENCE public.moderation_member_bans_generation_seq TO {reader}"), "sequence privilege differs:"),
        ("GRANT USAGE ON SEQUENCE public.moderation_member_bans_generation_seq TO PUBLIC".to_owned(), "sequence privilege differs:"),
    ] {
        require(transactional_drift(pool, roles, &change).await?.iter().any(|f| f.starts_with(expected)), &format!("missed member drift: {change}"))?;
    }
    require(
        findings(pool, roles).await?.is_empty(),
        "member probes left drift",
    )
}

fn store_error(_: StoreError) -> sqlx::Error {
    sqlx::Error::InvalidArgument("runtime member store operation failed".to_owned())
}

async fn exercise_member_store(pool: &PgPool, runtime: &str) -> Result<(), sqlx::Error> {
    let setup = format!("SET ROLE {runtime}; SET search_path = public");
    let runtime_pool = PgPoolOptions::new()
        .max_connections(1)
        .after_connect(move |connection, _| {
            let sql = setup.clone();
            Box::pin(async move {
                sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect_with(pool.connect_options().as_ref().clone())
        .await?;
    let result = async {
        let store = PgMemberModerationStore::new(runtime_pool.clone(), "roles-member");
        let now = "2026-01-01T00:00:00Z";
        let due = "2026-01-01T00:01:00Z";
        require(matches!(store.claim("roles-member", "warn", "warn", "hash", now).await.map_err(store_error)?, ClaimState::Claimed), "runtime did not claim")?;
        store.add_warning("roles-warning", "roles-member", "member", "actor", "probe", "roles-warning", now).await.map_err(store_error)?;
        store.record_audit(&AuditRow {
            request_id: "roles-warning".to_owned(),
            guild_id: "roles-member".to_owned(),
            actor_id: "actor".to_owned(),
            action: "warn",
            target_id: Some("member".to_owned()),
            reason: "probe".to_owned(),
            outcome: "accepted",
            idempotency_key: "warn".to_owned(),
            metadata_json: "{}".to_owned(),
        }).await.map_err(store_error)?;
        store.complete("roles-member", "warn", "accepted", "{}", now).await.map_err(store_error)?;
        require(matches!(store.claim("roles-member", "warn", "warn", "hash", now).await.map_err(store_error)?, ClaimState::Replayed { .. }), "runtime did not replay")?;
        store.claim("roles-member", "release", "warn", "hash", now).await.map_err(store_error)?;
        store.release("roles-member", "release").await.map_err(store_error)?;
        let attempt = store.stage_unban("roles-member", "member", due, "probe", "roles-expiry", now).await.map_err(store_error)?;
        require(attempt.generation > 0, "runtime did not allocate ban generation")?;
        store.confirm_ban_attempt("roles-member", "member", "roles-expiry", attempt, now).await.map_err(store_error)?;
        store.activate_staged_unban("roles-member", "member", "roles-expiry", now).await.map_err(store_error)?;
        let jobs = store.claim_due_unbans("roles-member", due, 1).await.map_err(store_error)?;
        require(jobs.len() == 1, "runtime did not claim expiry")?;
        let job = &jobs[0];
        require(store.owns_unban_claim(&job.request_id, &job.claim_token).await.map_err(store_error)?, "runtime lost expiry claim")?;
        store.requeue_unban(&job.request_id, &job.claim_token).await.map_err(store_error)?;
        let jobs = store.claim_due_unbans("roles-member", due, 1).await.map_err(store_error)?;
        require(jobs.len() == 1, "runtime did not reclaim expiry")?;
        store.complete_unban(&jobs[0].request_id, &jobs[0].claim_token).await.map_err(store_error)?;
        sqlx::raw_sql("UPDATE public.moderation_warnings SET reason = 'updated' WHERE guild_id = 'roles-member'; UPDATE public.moderation_audit SET reason = 'updated' WHERE guild_id = 'roles-member'").execute(&runtime_pool).await?;
        for table in MEMBER_TABLES {
            let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM public.{table} WHERE guild_id = 'roles-member'"))).fetch_one(&runtime_pool).await?;
            require(count == 1, "runtime member ledger CRUD differed")?;
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DELETE FROM public.{table} WHERE guild_id = 'roles-member'"))).execute(&runtime_pool).await?;
        }
        Ok(())
    }.await;
    runtime_pool.close().await;
    result
}

async fn automod_runtime_role_regression(
    pool: &PgPool,
    roles: &[String],
) -> Result<(), sqlx::Error> {
    as_role(
        pool,
        &roles[1],
        r#"INSERT INTO public.automod_delivery_claims
            (guild_id, message_id, delivery_kind, dry_run, request_hash)
            VALUES ('g', 'automod-probe', 'create', false, 'hash')
            ON CONFLICT DO NOTHING RETURNING claim_token;
        SELECT claim_token, mutation_started, counted, released
            FROM public.automod_delivery_claims
            WHERE guild_id = 'g' AND message_id = 'automod-probe' FOR UPDATE;
        INSERT INTO public.automod_processed_messages (guild_id, message_id, user_id, processed_at)
            VALUES ('g', 'automod-probe', 'm', '2026-01-01T00:00:00Z')
            ON CONFLICT (guild_id, message_id) DO NOTHING;
        INSERT INTO public.automod_processed_messages (guild_id, message_id, user_id, processed_at)
            VALUES ('g', 'automod-probe', 'm', '2026-01-01T00:00:00Z')
            ON CONFLICT (guild_id, message_id) DO NOTHING;
        INSERT INTO public.automod_violations
            (guild_id, user_id, violation_count, last_filter, last_message_id, updated_at)
            VALUES ('g', 'm', 1, 'links', 'automod-probe', '2026-01-01T00:00:00Z');
        INSERT INTO public.automod_violations
            (guild_id, user_id, violation_count, last_filter, last_message_id, updated_at)
            VALUES ('g', 'm', 1, 'links', 'automod-probe', '2026-01-01T00:00:00Z')
            ON CONFLICT (guild_id, user_id) DO UPDATE
                SET violation_count = automod_violations.violation_count + 1
            RETURNING violation_count;
        UPDATE public.automod_processed_messages SET processed_at = '2026-01-01T00:00:01Z'
            WHERE guild_id = 'g' AND message_id = 'automod-probe';
        UPDATE public.automod_delivery_claims
            SET counted = true, matched_filter = 'links', matched_guild_id = 'g',
                matched_channel_id = 'c', matched_message_id = 'automod-probe',
                matched_author_id = 'm', released = false, mutation_started = true,
                result_json = '{"outcome":"probe"}', completed_at = CURRENT_TIMESTAMP
            WHERE guild_id = 'g' AND message_id = 'automod-probe';
        DO $automod$
        BEGIN
            IF NOT EXISTS (
                SELECT FROM public.automod_processed_messages p
                JOIN public.automod_violations v ON v.guild_id = p.guild_id AND v.user_id = p.user_id
                JOIN public.automod_delivery_claims c ON c.guild_id = p.guild_id AND c.message_id = p.message_id
                WHERE p.guild_id = 'g' AND p.message_id = 'automod-probe'
                    AND v.violation_count = 2 AND c.counted AND c.mutation_started
                    AND c.matched_author_id = 'm' AND c.result_json IS NOT NULL
            ) THEN
                RAISE EXCEPTION 'runtime claim/ledger DML did not persist';
            END IF;
        END;
        $automod$;
        DELETE FROM public.automod_delivery_claims WHERE guild_id = 'g' AND message_id = 'automod-probe';
        DELETE FROM public.automod_processed_messages WHERE guild_id = 'g' AND message_id = 'automod-probe';
        DELETE FROM public.automod_violations WHERE guild_id = 'g' AND user_id = 'm';"#,
    )
    .await?;
    for table in [
        "automod_violations",
        "automod_processed_messages",
        "automod_delivery_claims",
    ] {
        let relation = format!("public.{table}");
        require(
            sqlx::query_scalar::<_, bool>(
                r#"SELECT has_table_privilege($1::text, $3::text, 'SELECT')
                    AND has_table_privilege($1::text, $3::text, 'INSERT')
                    AND has_table_privilege($1::text, $3::text, 'UPDATE')
                    AND has_table_privilege($1::text, $3::text, 'DELETE')
                    AND NOT has_table_privilege($1::text, $3::text, 'TRUNCATE, REFERENCES, TRIGGER')
                    AND NOT has_table_privilege($2::text, $3::text, 'SELECT, INSERT, UPDATE, DELETE, TRUNCATE, REFERENCES, TRIGGER')"#,
            )
            .bind(&roles[1])
            .bind(&roles[2])
            .bind(&relation)
            .fetch_one(pool)
            .await?,
            &format!("automod least-privilege ACL differs: {relation}"),
        )?;
        denied(
            pool,
            &roles[1],
            &format!("ALTER TABLE {relation} ADD COLUMN forbidden int"),
        )
        .await?;
        denied(pool, &roles[1], &format!("TRUNCATE {relation}")).await?;
        for sql in [
            format!("SELECT * FROM {relation}"),
            format!("INSERT INTO {relation} DEFAULT VALUES"),
            format!("UPDATE {relation} SET guild_id = 'forbidden'"),
            format!("DELETE FROM {relation}"),
        ] {
            denied(pool, &roles[2], &sql).await?;
        }
    }
    Ok(())
}

async fn role_matrix_b2_regression(pool: &PgPool, roles: &[String]) -> Result<(), sqlx::Error> {
    as_role(
        pool,
        &roles[1],
        r#"INSERT INTO public.feed_relays
            (id, guild_id, channel_id, kind, source, created_by, created_at, updated_at)
            VALUES ('role-probe-feed', 'g', 'c', 'rss', 'https://example.com/rss',
                    'tester', now(), now());
        SELECT * FROM public.feed_relays WHERE id = 'role-probe-feed';
        UPDATE public.feed_relays SET last_checked_at = now() WHERE id = 'role-probe-feed';
        INSERT INTO public.feed_deliveries
            (feed_id, item_key, nonce, state, first_seen_at)
            VALUES ('role-probe-feed', 'item1', 'n1', 'pending', now());
        SELECT * FROM public.feed_deliveries WHERE feed_id = 'role-probe-feed';
        UPDATE public.feed_deliveries SET state = 'delivered', delivered_at = now()
            WHERE feed_id = 'role-probe-feed' AND item_key = 'item1';
        DELETE FROM public.feed_deliveries WHERE feed_id = 'role-probe-feed';
        DELETE FROM public.feed_relays WHERE id = 'role-probe-feed';"#,
    )
    .await?;
    as_role(
        pool,
        &roles[1],
        r#"INSERT INTO public.join_risk_flags
            (event_id, guild_id, member_id, account_created_at, joined_at, source,
             score, reasons_json, bulk_join_window, flagged, created_at)
            VALUES ('risk-probe', 'g', 'm', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z',
                    'test', 5, '[]', false, true, '2026-01-01T00:00:00Z');
        SELECT * FROM public.join_risk_flags WHERE event_id = 'risk-probe';
        UPDATE public.join_risk_flags SET flagged = false WHERE event_id = 'risk-probe';
        DELETE FROM public.join_risk_flags WHERE event_id = 'risk-probe';"#,
    )
    .await?;
    as_role(
        pool,
        &roles[1],
        r#"INSERT INTO public.moderation_idempotency
            (guild_id, idempotency_key, action, request_hash, state, claimed_at)
            VALUES ('g', 'probe-exec', 'lockdown', 'hash', 'claimed', '2026-01-01T00:00:00Z');
        INSERT INTO public.moderation_channel_executions
            (channel_id, guild_id, idempotency_key, claim_token)
            VALUES ('c', 'g', 'probe-exec', 'tok');
        SELECT * FROM public.moderation_channel_executions WHERE channel_id = 'c';
        UPDATE public.moderation_channel_executions SET claim_token = 'tok2' WHERE channel_id = 'c';
        DELETE FROM public.moderation_channel_executions WHERE channel_id = 'c';
        DELETE FROM public.moderation_idempotency WHERE guild_id = 'g' AND idempotency_key = 'probe-exec';"#,
    )
    .await?;
    as_role(
        pool,
        &roles[1],
        r#"INSERT INTO public.containment_events
            (audit_entry_id, guild_id, action, weight, occurred_at, state, reason, created_at)
            VALUES ('contain-probe', 'g', 'test', 1, '2026-01-01T00:00:00Z', 'observe', 'probe',
                    '2026-01-01T00:00:00Z');
        SELECT * FROM public.containment_events WHERE audit_entry_id = 'contain-probe';
        UPDATE public.containment_events SET state = 'ignored' WHERE audit_entry_id = 'contain-probe';
        INSERT INTO public.containment_incidents
            (id, guild_id, executor_id, trigger_audit_entry_id, heat, state, started_at)
            VALUES ('incident-probe', 'g', 'e', 'contain-probe', 10, 'containing',
                    '2026-01-01T00:00:00Z');
        SELECT * FROM public.containment_incidents WHERE id = 'incident-probe';
        UPDATE public.containment_incidents SET state = 'contained' WHERE id = 'incident-probe';
        DELETE FROM public.containment_incidents WHERE id = 'incident-probe';
        DELETE FROM public.containment_events WHERE audit_entry_id = 'contain-probe';"#,
    )
    .await?;
    as_role(
        pool,
        &roles[0],
        r#"INSERT INTO public.member_erasure_audit (actor) VALUES ('role-probe');
        SELECT * FROM public.member_erasure_audit WHERE actor = 'role-probe';
        DELETE FROM public.member_erasure_audit WHERE actor = 'role-probe';
        INSERT INTO public.invite_campaigns (slug, invite_code, label, created_at)
            VALUES ('role-probe-1', 'code1', 'probe', now());
        SELECT * FROM public.invite_campaigns WHERE slug = 'role-probe-1';
        UPDATE public.invite_campaigns SET label = 'probe2' WHERE slug = 'role-probe-1';
        DELETE FROM public.invite_campaigns WHERE slug = 'role-probe-1';"#,
    )
    .await?;
    for table in [
        "feed_relays",
        "feed_deliveries",
        "join_risk_flags",
        "moderation_channel_executions",
        "containment_events",
        "containment_incidents",
    ] {
        let relation = format!("public.{table}");
        require(
            sqlx::query_scalar::<_, bool>(
                r#"SELECT has_table_privilege($1::text, $3::text, 'SELECT')
                    AND has_table_privilege($1::text, $3::text, 'INSERT')
                    AND has_table_privilege($1::text, $3::text, 'UPDATE')
                    AND has_table_privilege($1::text, $3::text, 'DELETE')
                    AND NOT has_table_privilege($1::text, $3::text, 'TRUNCATE, REFERENCES, TRIGGER')
                    AND NOT has_table_privilege($2::text, $3::text, 'SELECT, INSERT, UPDATE, DELETE, TRUNCATE, REFERENCES, TRIGGER')"#,
            )
            .bind(&roles[1])
            .bind(&roles[2])
            .bind(&relation)
            .fetch_one(pool)
            .await?,
            &format!("b2 runtime least-privilege ACL differs: {relation}"),
        )?;
        denied(pool, &roles[1], &format!("TRUNCATE {relation}")).await?;
        let update = match table {
            "feed_relays" => format!("UPDATE {relation} SET source = 'forbidden'"),
            "feed_deliveries" => format!("UPDATE {relation} SET state = 'delivered'"),
            "join_risk_flags" => format!("UPDATE {relation} SET flagged = false"),
            "moderation_channel_executions" => {
                format!("UPDATE {relation} SET claim_token = 'forbidden'")
            }
            "containment_events" => format!("UPDATE {relation} SET state = 'ignored'"),
            "containment_incidents" => format!("UPDATE {relation} SET state = 'contained'"),
            _ => unreachable!("b2 runtime table"),
        };
        for sql in [
            format!("SELECT * FROM {relation}"),
            format!("INSERT INTO {relation} DEFAULT VALUES"),
            update,
            format!("DELETE FROM {relation}"),
        ] {
            denied(pool, &roles[2], &sql).await?;
        }
    }
    for table in ["member_erasure_audit", "invite_campaigns"] {
        let relation = format!("public.{table}");
        require(
            sqlx::query_scalar::<_, bool>(
                r#"SELECT NOT has_table_privilege($1::text, $3::text, 'SELECT, INSERT, UPDATE, DELETE, TRUNCATE, REFERENCES, TRIGGER')
                    AND NOT has_table_privilege($2::text, $3::text, 'SELECT, INSERT, UPDATE, DELETE, TRUNCATE, REFERENCES, TRIGGER')"#,
            )
            .bind(&roles[1])
            .bind(&roles[2])
            .bind(&relation)
            .fetch_one(pool)
            .await?,
            &format!("b2 migrator-only table exposed: {relation}"),
        )?;
        let (insert, update) = match table {
            "member_erasure_audit" => (
                format!("INSERT INTO {relation} (actor) VALUES ('denied-probe')"),
                format!("UPDATE {relation} SET actor = 'denied'"),
            ),
            "invite_campaigns" => (
                format!(
                    "INSERT INTO {relation} (slug, invite_code, label) VALUES ('denied-probe-1', 'c', 'l')"
                ),
                format!("UPDATE {relation} SET label = 'denied'"),
            ),
            _ => unreachable!("b2 migrator table"),
        };
        for sql in [
            format!("SELECT * FROM {relation}"),
            insert,
            update,
            format!("DELETE FROM {relation}"),
            format!("TRUNCATE {relation}"),
        ] {
            denied(pool, &roles[1], &sql).await?;
            denied(pool, &roles[2], &sql).await?;
        }
    }
    Ok(())
}

/// Read-only migration-plan identity: SELECT on bot tables, the admission
/// lane and the ledger; no DML, DDL, sequence, function or web-view access.
/// Denied operations must stay denied; granted reads must keep working.
async fn migrator_ro_probes(pool: &PgPool, roles: &[String]) -> Result<(), sqlx::Error> {
    let ro = &roles[3];
    as_role(
        pool,
        ro,
        "SELECT version FROM public._sqlx_migrations; SELECT * FROM public.members; \
         SELECT * FROM public.retention_guild_purge_queue; \
         SELECT * FROM public.retention_deletion_requests; \
         SELECT * FROM public.discord_send_admission; \
         SELECT * FROM public.voice_create_reservations; SELECT * FROM public.events",
    )
    .await?;
    require(
        sqlx::query_scalar::<_, bool>(
            r#"SELECT has_table_privilege($1::text, 'public.members', 'SELECT')
                AND has_table_privilege($1::text, 'public._sqlx_migrations', 'SELECT')
                AND has_table_privilege($1::text, 'public.discord_send_admission', 'SELECT')
                AND has_table_privilege($1::text, 'public.voice_create_reservations', 'SELECT')
                AND NOT has_table_privilege($1::text, 'public.voice_create_reservations', 'INSERT, UPDATE, DELETE, TRUNCATE, REFERENCES, TRIGGER')
                AND NOT has_table_privilege($1::text, 'public.members', 'INSERT, UPDATE, DELETE, TRUNCATE, REFERENCES, TRIGGER')
                AND NOT has_table_privilege($1::text, 'public.member_erasure_audit', 'SELECT')
                AND NOT has_table_privilege($1::text, 'public.invite_campaigns', 'SELECT')
                AND NOT has_schema_privilege($1::text, 'public', 'CREATE')
                AND NOT has_schema_privilege($1::text, 'web_v1', 'CREATE')
                AND NOT has_database_privilege($1::text, current_database(), 'CREATE')
                AND NOT has_database_privilege($1::text, current_database(), 'TEMP')
                AND NOT has_sequence_privilege($1::text, 'public.guild_settings_cas_seq', 'USAGE, SELECT, UPDATE')
                AND NOT has_function_privilege($1::text, 'public.guild_settings_assign_version()', 'EXECUTE')"#,
        )
        .bind(ro)
        .fetch_one(pool)
        .await?,
        "read-only migrator least-privilege ACL differs",
    )?;
    for sql in [
        "INSERT INTO public.members (member_id) VALUES ('ro-probe')",
        "UPDATE public.members SET member_id = 'ro-probe'",
        "DELETE FROM public.members",
        "TRUNCATE public.members",
        "INSERT INTO public.discord_send_admission (token_key) VALUES ('ro-probe')",
        "INSERT INTO public.voice_create_reservations (id, guild_id, user_id, created_at) VALUES ('ro-probe', '1', '2', now())",
        "UPDATE public.voice_create_reservations SET settled_at = now()",
        "DELETE FROM public.voice_create_reservations",
        "TRUNCATE public.voice_create_reservations",
        "INSERT INTO public._sqlx_migrations (version) VALUES (-1)",
        "CREATE TABLE public.ro_probe (id int)",
        "CREATE TEMP TABLE ro_probe (id int)",
        "CREATE SCHEMA ro_probe",
        "ALTER TABLE public.members ADD COLUMN forbidden int",
        "SELECT nextval('public.guild_settings_cas_seq')",
        "SELECT last_value FROM public.guild_settings_cas_seq",
        "SELECT public.guild_settings_assign_version()",
        "SELECT * FROM web_v1.members",
        "SELECT * FROM public.member_erasure_audit",
        "SELECT * FROM public.invite_campaigns",
        "SELECT * FROM public.retention_alerts",
        "SELECT * FROM public.retention_purge_checks",
        "COPY public.retention_alerts TO STDOUT",
        "COPY public.retention_purge_checks (removal_id) TO STDOUT",
    ] {
        denied(pool, ro, sql).await?;
    }
    // Non-superuser escalation fence: a login holding only the read-only
    // group cannot SET ROLE into the migrator group. (The pooled acceptance
    // connection is the bootstrap superuser, for whom any nested SET ROLE
    // trivially succeeds, so this needs its own least-privilege login.)
    let login = format!("{ro}_login");
    execute(pool, format!("CREATE ROLE {login} LOGIN")).await?;
    execute(pool, format!("GRANT {ro} TO {login}")).await?;
    let probe = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(pool.connect_options().as_ref().clone().username(&login))
        .await?;
    let escalated = sqlx::query_scalar::<_, bool>("SELECT pg_has_role(current_user, $1, 'MEMBER')")
        .bind(&roles[0])
        .fetch_one(&probe)
        .await?;
    require(!escalated, "read-only login is a migrator member")?;
    let denied_set = sqlx::raw_sql(sqlx::AssertSqlSafe(format!("SET ROLE {}", roles[0])))
        .execute(&probe)
        .await;
    probe.close().await;
    read_only_login_probes(pool, roles, &login).await?;
    execute(pool, format!("REVOKE {ro} FROM {login}")).await?;
    execute(pool, format!("DROP ROLE {login}")).await?;
    require(
        matches!(denied_set, Err(sqlx::Error::Database(error)) if error.code().as_deref() == Some("42501")),
        "read-only login SET ROLE into migrator was not denied",
    )?;
    Ok(())
}

/// The staging check refuses a login that can read what the read-only group must not,
/// whichever way it got there. Group verification cannot see a grant to the login itself.
async fn read_only_login_probes(
    pool: &PgPool,
    roles: &[String],
    login: &str,
) -> Result<(), sqlx::Error> {
    let ro = &roles[3];
    let check = isolated(
        include_str!("../../../sql/verify_read_only_login.sql"),
        roles,
    );
    let options = pool.connect_options().as_ref().clone().username(login);
    let options = options.options([("default_transaction_read_only", "on")]);
    let passes = async || {
        let probe = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options.clone())
            .await?;
        let passes = sqlx::query_scalar::<_, bool>(sqlx::AssertSqlSafe(check.clone()))
            .fetch_one(&probe)
            .await;
        probe.close().await;
        passes
    };
    require(passes().await?, "the read-only login did not pass")?;
    for grant in [
        "SELECT ON public.retention_alerts",
        "SELECT (guild_purges_overdue) ON public.retention_alerts",
        "SELECT ON public.retention_purge_checks",
        "SELECT (removal_id) ON public.retention_purge_checks",
    ] {
        for grantee in [login, ro, "PUBLIC"] {
            execute(pool, format!("GRANT {grant} TO {grantee}")).await?;
            let passed = passes().await;
            execute(pool, format!("REVOKE {grant} FROM {grantee}")).await?;
            require(!passed?, &format!("login check missed GRANT {grant}"))?;
        }
    }
    require(passes().await?, "the read-only login did not pass again")
}

/// Runs the login check as `login` the way the bot does: one read-only
/// transaction that must not even be assigned a write transaction id.
async fn login_findings(pool: &PgPool, login: &str, sql: &str) -> Result<Vec<String>, sqlx::Error> {
    let probe = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(pool.connect_options().as_ref().clone().username(login))
        .await?;
    let result = async {
        let mut tx = probe.begin().await?;
        sqlx::raw_sql("SET TRANSACTION READ ONLY; SET LOCAL search_path = pg_catalog, pg_temp;")
            .execute(&mut *tx)
            .await?;
        let found: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_owned()))
            .fetch_all(&mut *tx)
            .await?;
        let wrote: bool = sqlx::query_scalar("SELECT pg_current_xact_id_if_assigned() IS NOT NULL")
            .fetch_one(&mut *tx)
            .await?;
        tx.rollback().await?;
        require(!wrote, "login check assigned a write transaction id")?;
        Ok(found)
    }
    .await;
    probe.close().await;
    result
}

/// The runtime login check passes only for a login that inherits the runtime
/// group's matrix privileges without owner, migrator or superuser powers, and
/// names what is wrong for every other login without naming the login.
async fn runtime_login_probes(pool: &PgPool, roles: &[String]) -> Result<(), sqlx::Error> {
    let (migrator, runtime) = (&roles[0], &roles[1]);
    let check = isolated(&database_roles::login_verification_sql(), roles);
    let [member, stranger, noinherit, migrating] =
        ["lm", "ls", "ln", "lg"].map(|suffix| format!("{runtime}_{suffix}"));
    let setup = format!(
        "CREATE ROLE {member} LOGIN; GRANT {runtime} TO {member};
         CREATE ROLE {stranger} LOGIN; CREATE ROLE {noinherit} LOGIN NOINHERIT;
         GRANT {runtime} TO {noinherit};
         GRANT CONNECT ON DATABASE {db} TO {stranger}, {noinherit};
         CREATE ROLE {migrating} LOGIN; GRANT {runtime}, {migrator} TO {migrating};",
        db = sqlx::query_scalar::<_, String>("SELECT quote_ident(current_database())")
            .fetch_one(pool)
            .await?,
    );
    execute(pool, setup).await?;
    let result = async {
        let scratch: String = sqlx::query_scalar("SELECT current_database()")
            .fetch_one(pool)
            .await?;
        let mut seen = Vec::new();

        let found = login_findings(pool, &member, &check).await?;
        require(found.is_empty(), "runtime member login did not pass")?;
        let options = pool.connect_options().as_ref().clone().username(&member);
        let reported = database_roles::verify_login(&options).await?;
        // The member's username has no dot, so the branch line is empty.
        let identity = format!(
            "{}\n{}\n{scratch}\n",
            options.get_host().to_ascii_lowercase(),
            options.get_port()
        );
        let digest = <sha2::Sha256 as sha2::Digest>::digest(identity.as_bytes());
        require(
            reported.target == hex::encode(&digest[..8]),
            "login check target is not the hashed host, port, database and branch",
        )?;
        // The shipped check names groups this cluster isolates, so the member
        // fails it: the wrapper must return exactly those findings.
        let unrewritten =
            login_findings(pool, &member, &database_roles::login_verification_sql()).await?;
        require(
            !unrewritten.is_empty() && reported.findings == unrewritten,
            "login check wrapper did not return the check's findings",
        )?;

        let stranger_found = login_findings(pool, &stranger, &check).await?;
        for expected in [
            "login is not a runtime group member",
            "missing privilege: schema public/USAGE",
            "missing privilege: public.member_levels/DELETE",
        ] {
            require(
                stranger_found.iter().any(|f| f == expected),
                "nonmember login finding missing",
            )?;
        }
        seen.extend(stranger_found);

        let noinherit_found = login_findings(pool, &noinherit, &check).await?;
        require(
            noinherit_found
                .iter()
                .any(|f| f == "login does not inherit the runtime group"),
            "NOINHERIT login passed",
        )?;
        seen.extend(noinherit_found);

        let migrating_found = login_findings(pool, &migrating, &check).await?;
        require(
            migrating_found
                .iter()
                .any(|f| f == "login is a migrator group member")
                && migrating_found
                    .iter()
                    .any(|f| f == "login owns public.member_levels"),
            "migrator member login passed",
        )?;
        seen.extend(migrating_found);

        let superuser_found: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(check.clone()))
            .fetch_all(pool)
            .await?;
        require(
            superuser_found
                .iter()
                .any(|f| f == "login has attribute SUPERUSER"),
            "superuser login passed",
        )?;
        seen.extend(superuser_found);

        execute(
            pool,
            format!("REVOKE DELETE ON public.member_levels FROM {runtime}"),
        )
        .await?;
        let revoked = login_findings(pool, &member, &check).await;
        execute(
            pool,
            format!("GRANT DELETE ON public.member_levels TO {runtime}"),
        )
        .await?;
        require(
            revoked? == ["missing privilege: public.member_levels/DELETE"],
            "revoked runtime privilege was not the only finding",
        )?;

        let absent_group = [
            migrator.clone(),
            format!("{runtime}_absent"),
            roles[2].clone(),
            roles[3].clone(),
        ];
        let absent = isolated(&database_roles::login_verification_sql(), &absent_group);
        require(
            login_findings(pool, &member, &absent).await? == ["runtime group missing"],
            "absent runtime group was not reported",
        )?;

        let matrix_end = ") objects(schema_name, name, kind)";
        require(
            check.matches(matrix_end).count() == 1,
            "matrix end not found",
        )?;
        let later = check.replace(
            matrix_end,
            ", ('public', 'zz_login_later', 'table')) objects(schema_name, name, kind)",
        );
        let before = login_findings(pool, &member, &later).await?;
        require(
            before == ["missing relation: public.zz_login_later"],
            "absent table before its migration was not the only finding",
        )?;
        seen.extend(before);
        execute(
            pool,
            format!(
                "CREATE TABLE public.zz_login_later (id int);
                 GRANT SELECT, INSERT, UPDATE, DELETE ON public.zz_login_later TO {runtime}"
            ),
        )
        .await?;
        let after = login_findings(pool, &member, &later).await;
        execute(pool, "DROP TABLE public.zz_login_later".to_owned()).await?;
        require(
            after?.is_empty(),
            "granted table after its migration did not pass",
        )?;

        let marker = scratch.split('_').next().unwrap_or(&scratch);
        require(
            seen.iter().all(|finding| !finding.contains(marker)),
            "a login finding named the login or the database",
        )
    }
    .await;
    execute(
        pool,
        format!(
            "DROP OWNED BY {member}, {stranger}, {noinherit}, {migrating};
             DROP ROLE IF EXISTS {member}, {stranger}, {noinherit}, {migrating}"
        ),
    )
    .await?;
    result
}

async fn verifier_gap_regressions(pool: &PgPool, roles: &[String]) -> Result<(), sqlx::Error> {
    let (migrator, runtime, reader) = (&roles[0], &roles[1], &roles[2]);
    as_role(pool, reader, "SELECT count(*) FROM pg_catalog.pg_class; SELECT count(*) FROM information_schema.columns; SELECT pg_catalog.lower('OK')").await?;
    denied(pool, reader, "SELECT rolname FROM pg_catalog.pg_authid").await?;
    denied(
        pool,
        runtime,
        "SET LOCAL session_replication_role = replica",
    )
    .await?;
    for (change, expected) in [
        (format!("GRANT SET ON PARAMETER session_replication_role TO {runtime}"), "unexpected parameter privilege:"),
        (format!("GRANT ALTER SYSTEM ON PARAMETER session_replication_role TO {migrator}"), "unexpected parameter privilege:"),
        (format!("GRANT SET ON PARAMETER session_replication_role TO {reader} WITH GRANT OPTION"), "unexpected parameter privilege:"),
        (format!("GRANT SET, ALTER SYSTEM ON PARAMETER \"{runtime}.probe\" TO PUBLIC"), "unexpected parameter privilege:"),
        (format!("GRANT SELECT ON pg_catalog.pg_authid TO {reader}"), "unexpected system privilege:"),
        (format!("GRANT SELECT (rolpassword) ON pg_catalog.pg_authid TO {reader}"), "unexpected system privilege:"),
        ("GRANT SELECT ON pg_catalog.pg_authid TO PUBLIC".to_owned(), "unexpected system privilege:"),
        (format!("GRANT EXECUTE ON FUNCTION pg_catalog.pg_read_file(text) TO {reader}"), "unexpected system privilege:"),
        ("GRANT EXECUTE ON FUNCTION pg_catalog.pg_read_file(text) TO PUBLIC".to_owned(), "unexpected system privilege:"),
        (format!("GRANT SELECT ON pg_catalog.pg_class TO {reader} WITH GRANT OPTION"), "unexpected system privilege:"),
        (format!("ALTER FUNCTION pg_catalog.lower(text) OWNER TO {reader}"), "unexpected system owner:"),
        (format!("ALTER SCHEMA information_schema OWNER TO {runtime}"), "unexpected system owner:"),
        ("ALTER SEQUENCE public.events_id_seq OWNED BY NONE; ALTER SEQUENCE public.events_id_seq OWNER TO agent_test".to_owned(), "object kind/owner differs:"),
        (format!("REVOKE SELECT ON public.members FROM {migrator}"), "missing table privilege:"),
        (format!("REVOKE EXECUTE ON FUNCTION web_v1._iso(timestamptz) FROM {migrator}"), "missing function EXECUTE:"),
        (format!("ALTER SEQUENCE public.events_id_seq OWNED BY NONE; REVOKE USAGE, SELECT ON SEQUENCE public.events_id_seq FROM {runtime}"), "sequence privilege differs:"),
        (format!("REVOKE USAGE ON SEQUENCE public.guild_settings_cas_seq FROM {runtime}"), "sequence privilege differs:"),
        (format!("REVOKE SELECT ON SEQUENCE public.guild_settings_cas_seq FROM {runtime}"), "sequence privilege differs:"),
        (format!("GRANT UPDATE ON SEQUENCE public.guild_settings_cas_seq TO {runtime}"), "sequence privilege differs:"),
        (format!("GRANT USAGE, SELECT, UPDATE ON SEQUENCE public.guild_settings_cas_seq TO {reader}"), "sequence privilege differs:"),
        ("GRANT USAGE, SELECT ON SEQUENCE public.guild_settings_cas_seq TO PUBLIC".to_owned(), "sequence privilege differs:"),
        (format!("GRANT EXECUTE ON FUNCTION public.guild_settings_assign_version() TO {runtime}"), "function privilege differs:"),
        ("GRANT EXECUTE ON FUNCTION public.guild_settings_assign_version() TO PUBLIC".to_owned(), "function privilege differs:"),
        ("ALTER FUNCTION public.guild_settings_assign_version() SECURITY DEFINER".to_owned(), "function owner/security differs:"),
        ("CREATE SCHEMA provider_ext; CREATE FUNCTION provider_ext.probe() RETURNS integer LANGUAGE sql AS 'SELECT 1'; GRANT USAGE ON SCHEMA provider_ext TO PUBLIC".to_owned(), "function privilege differs:"),
    ] {
        let detected = transactional_drift(pool, roles, &change).await?;
        require(detected.iter().any(|f| f.starts_with(expected)), &format!("missed drift: {change}"))?;
        require(findings(pool, roles).await?.is_empty(), "rollback drifted")?;
    }
    // Managed Postgres (PlanetScale `hypopg` in `pscale_extensions`) installs
    // functions with default PUBLIC EXECUTE in a provider-owned schema nobody
    // else may use. They are not callable, so they are not drift.
    require(
        transactional_drift(
            pool,
            roles,
            "CREATE SCHEMA provider_ext; CREATE FUNCTION provider_ext.probe() RETURNS integer LANGUAGE sql AS 'SELECT 1'",
        )
        .await?
        .is_empty(),
        "unreachable provider-schema function reported as drift",
    )?;
    for spelling in ["true", "on", "yes", "1", "t", "y", "TRUE", "ON"] {
        let change = format!("ALTER VIEW web_v1.members SET (security_invoker = '{spelling}')");
        let detected = transactional_drift(pool, roles, &change).await?;
        require(
            detected
                .iter()
                .any(|f| f.starts_with("security_invoker view:")),
            &format!("missed boolean: {spelling}"),
        )?;
    }
    for spelling in ["false", "off", "no", "0", "f", "n", "FALSE", "OFF"] {
        let change = format!("ALTER VIEW web_v1.members SET (security_invoker = '{spelling}')");
        require(
            transactional_drift(pool, roles, &change).await?.is_empty(),
            &format!("false boolean drifted: {spelling}"),
        )?;
    }
    execute(pool, format!("REVOKE SELECT ON public.members FROM {migrator}; REVOKE EXECUTE ON FUNCTION web_v1._iso(timestamptz) FROM {migrator}; ALTER SEQUENCE public.events_id_seq OWNED BY NONE; REVOKE USAGE, SELECT ON SEQUENCE public.events_id_seq FROM {runtime}")).await?;
    execute(pool, isolated(&database_roles::plan(), roles)).await?;
    require(
        findings(pool, roles).await?.is_empty(),
        "reapplied plan did not repair required grants",
    )?;
    as_role(pool, reader, "SELECT * FROM web_v1.members").await?;
    as_role(pool, runtime, "INSERT INTO public.events (event_type, guild_id, occurred_at, source, idempotency_key) VALUES ('roles', 'roles', now(), 'roles', 'roles')").await?;
    execute(
        pool,
        "ALTER SEQUENCE public.events_id_seq OWNED BY public.events.id".to_owned(),
    )
    .await?;
    Ok(())
}

async fn transactional_drift(
    pool: &PgPool,
    roles: &[String],
    change: &str,
) -> Result<Vec<String>, sqlx::Error> {
    // Parameter ACLs and PUBLIC grants are transactional too: never leave a
    // cluster-wide test grant behind on an assertion or query failure.
    let mut tx = pool.begin().await?;
    let sql = include_str!("../../../sql/verify_database_roles.sql").replace(
        "-- @matrix",
        include_str!("../../../sql/database_role_matrix.sql"),
    );
    let result = async {
        sqlx::raw_sql(sqlx::AssertSqlSafe(change.to_owned()))
            .execute(&mut *tx)
            .await?;
        sqlx::raw_sql("SET LOCAL search_path = pg_catalog, pg_temp")
            .execute(&mut *tx)
            .await?;
        sqlx::query_scalar(sqlx::AssertSqlSafe(isolated(&sql, roles)))
            .fetch_all(&mut *tx)
            .await
    }
    .await;
    tx.rollback().await?;
    result
}

/// Staging ledger before the first bootstrap: the 29 migration versions the
/// pending set is computed against. Pending versions are derived as every
/// other source version, so later migrations join the pending set unlisted.
/// Every pending version now has an object-matrix row (the matrix backfill
/// covers 0370 containment claims, 0410 member erasure audit and 0411 invite
/// campaigns), so no version is excluded. A new migration that creates an
/// unmatrixed table fails this test at the final verify, by design.
const STAGING_LEDGER29: [i64; 29] = [
    1, 2, 120, 121, 122, 123, 140, 141, 150, 160, 170, 180, 190, 200, 210, 300, 310, 311, 320, 330,
    331, 332, 333, 334, 340, 350, 351, 360, 390,
];

/// The ephemeral self-grant must be gone after the plan commits: the
/// executing identity cannot SET the migrator group anymore. Runs inside a
/// rolled-back transaction so the pooled connection keeps no role state.
async fn cannot_set_role(pool: &PgPool, role: &str) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    let result = sqlx::raw_sql(sqlx::AssertSqlSafe(format!("SET LOCAL ROLE {role}")))
        .execute(&mut *tx)
        .await;
    tx.rollback().await?;
    match result {
        Err(sqlx::Error::Database(error)) if error.code().as_deref() == Some("42501") => Ok(()),
        _ => Err(sqlx::Error::InvalidArgument(format!(
            "{role} membership was not revoked"
        ))),
    }
}

/// One direct `pg_auth_members` row of the migrator group:
/// (member, grantor, ADMIN, INHERIT, SET). Cluster-wide, PostgreSQL 16+.
type Membership = (String, String, bool, bool, bool);

async fn memberships(admin: &PgPool, group: &str) -> Result<Vec<Membership>, sqlx::Error> {
    sqlx::query_as::<_, Membership>(
        "SELECT member_role.rolname, grantor.rolname, m.admin_option, m.inherit_option, m.set_option \
         FROM pg_auth_members m \
         JOIN pg_roles group_role ON group_role.oid = m.roleid \
         JOIN pg_roles member_role ON member_role.oid = m.member \
         JOIN pg_roles grantor ON grantor.oid = m.grantor \
         WHERE group_role.rolname = $1 \
         ORDER BY member_role.rolname, grantor.rolname",
    )
    .bind(group)
    .fetch_all(admin)
    .await
}

/// Run the full plan as one identity; a refused plan leaves the pooled
/// connection inside an aborted BEGIN, so roll back before returning.
async fn run_plan(pool: &PgPool, roles: &[String]) -> Result<(), sqlx::Error> {
    let result = execute(pool, isolated(&database_roles::plan(), roles)).await;
    if result.is_err() {
        sqlx::raw_sql("ROLLBACK").execute(pool).await?;
    }
    result
}

/// The plan must leave every direct row of the migrator group exactly as it
/// found it: same member, grantor and ADMIN/INHERIT/SET options.
async fn plan_preserves_memberships(
    admin: &PgPool,
    pool: &PgPool,
    roles: &[String],
    scenario: &str,
) -> Result<(), sqlx::Error> {
    let before = memberships(admin, &roles[0]).await?;
    run_plan(pool, roles).await?;
    require(
        memberships(admin, &roles[0]).await? == before,
        &format!("{scenario}: plan changed a pre-existing migrator membership"),
    )
}

/// Scenarios for the provisioning identity's direct migrator membership, run
/// in order against one fully migrated scratch database. With
/// `creation_self_grant` set, only the first scenario runs, with that
/// `createrole_self_grant` value active while the plan creates the groups.
async fn migrator_membership_scenarios(
    admin: &PgPool,
    provisioner_pool: &PgPool,
    superuser_pool: &PgPool,
    roles: &[String],
    provisioner: &str,
    superuser: &str,
    creation_self_grant: Option<&str>,
) -> Result<(), sqlx::Error> {
    let migrator = &roles[0];
    // 1. Absent membership: the plan creates the group; the creator's own
    // ADMIN-only row (distinct grantor) stays, and no membership granted by the
    // provisioning identity survives COMMIT, including the usable self-grant
    // PostgreSQL adds on CREATE ROLE when `createrole_self_grant` is set.
    if let Some(options) = creation_self_grant {
        execute(
            provisioner_pool,
            format!("SET createrole_self_grant = '{options}'"),
        )
        .await?;
    }
    let created = run_plan(provisioner_pool, roles).await;
    if creation_self_grant.is_some() {
        execute(provisioner_pool, "RESET createrole_self_grant".to_owned()).await?;
    }
    created?;
    let rows = memberships(admin, migrator).await?;
    require(
        rows.iter()
            .any(|(member, _, admin_option, _, _)| member == provisioner && *admin_option),
        "creator ADMIN membership was not preserved",
    )?;
    require(
        rows.iter()
            .all(|(_, grantor, _, _, _)| grantor != provisioner),
        "temporary self-grant survived the plan",
    )?;
    cannot_set_role(provisioner_pool, migrator).await?;
    if creation_self_grant.is_some() {
        return Ok(());
    }
    plan_preserves_memberships(admin, provisioner_pool, roles, "ADMIN-only row").await?;
    cannot_set_role(provisioner_pool, migrator).await?;
    execute(
        admin,
        format!("GRANT {migrator} TO {provisioner} WITH ADMIN FALSE, INHERIT TRUE, SET TRUE"),
    )
    .await?;
    plan_preserves_memberships(admin, provisioner_pool, roles, "operator-granted row").await?;
    execute(admin, format!("REVOKE {migrator} FROM {provisioner}")).await?;
    execute(
        admin,
        format!("GRANT {migrator} TO {provisioner} WITH ADMIN TRUE, INHERIT FALSE, SET FALSE"),
    )
    .await?;
    execute(
        provisioner_pool,
        format!(
            "GRANT {migrator} TO {provisioner} WITH ADMIN FALSE, INHERIT TRUE, SET TRUE \
             GRANTED BY {provisioner}"
        ),
    )
    .await?;
    plan_preserves_memberships(admin, provisioner_pool, roles, "self-granted usable row").await?;
    execute(
        admin,
        format!("GRANT {migrator} TO {superuser} WITH ADMIN FALSE, INHERIT TRUE, SET TRUE"),
    )
    .await?;
    plan_preserves_memberships(admin, superuser_pool, roles, "superuser membership").await?;
    execute(
        admin,
        format!("REVOKE {migrator} FROM {provisioner} GRANTED BY {provisioner}"),
    )
    .await?;
    execute(admin, format!("REVOKE {migrator} FROM {provisioner}")).await?;
    execute(
        admin,
        format!("GRANT {migrator} TO {provisioner} WITH ADMIN TRUE, INHERIT FALSE, SET FALSE"),
    )
    .await?;
    execute(
        provisioner_pool,
        format!(
            "GRANT {migrator} TO {provisioner} WITH ADMIN FALSE, INHERIT FALSE, SET FALSE \
             GRANTED BY {provisioner}"
        ),
    )
    .await?;
    let before = memberships(admin, migrator).await?;
    match run_plan(provisioner_pool, roles).await {
        Err(sqlx::Error::Database(error))
            if error.message().contains("refusing to change its options") => {}
        other => {
            return Err(sqlx::Error::InvalidArgument(format!(
                "unusable self-granted membership was not refused: {other:?}"
            )))
        }
    }
    require(
        memberships(admin, migrator).await? == before,
        "refused plan changed a membership",
    )
}

#[tokio::test]
async fn scratch_plan_preserves_preexisting_migrator_membership() {
    scratch_membership_run(None).await;
}

/// `createrole_self_grant` (PostgreSQL 16+) makes `CREATE ROLE` give the
/// creator a usable membership it granted itself; the plan must not leave it.
#[tokio::test]
async fn scratch_plan_removes_createrole_self_grant_membership() {
    scratch_membership_run(Some("set, inherit")).await;
}

async fn scratch_membership_run(creation_self_grant: Option<&str>) {
    let url = match std::env::var("TWO_ROLES_TEST_DATABASE_URL") {
        Ok(url) => url,
        Err(_) if std::env::var("GITHUB_ACTIONS").as_deref() == Ok("true") => TEST_URL.to_owned(),
        Err(_) => return,
    };
    let options = test_database::test_options(&url).expect("refusing non-test-container target");
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options.clone())
        .await
        .unwrap();
    let modern: bool =
        sqlx::query_scalar("SELECT current_setting('server_version_num')::integer >= 160000")
            .fetch_one(&admin)
            .await
            .unwrap();
    require(modern, "membership options need PostgreSQL 16 or newer").unwrap();
    let (name, roles) = names();
    let provisioner = format!("{name}_p");
    let superuser = format!("{name}_s");
    execute(
        &admin,
        format!("CREATE ROLE {provisioner} LOGIN CREATEROLE"),
    )
    .await
    .unwrap();
    execute(&admin, format!("CREATE ROLE {superuser} LOGIN SUPERUSER"))
        .await
        .unwrap();
    execute(
        &admin,
        format!("CREATE DATABASE {name} OWNER {provisioner}"),
    )
    .await
    .unwrap();
    let provisioner_pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options.clone().username(&provisioner).database(&name))
        .await
        .unwrap();
    let superuser_pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options.clone().username(&superuser).database(&name))
        .await
        .unwrap();
    let setup = async {
        for (_, migration) in migration_files() {
            execute(&provisioner_pool, isolated(&migration, &roles)).await?;
        }
        sqlx::raw_sql("CREATE TABLE public._sqlx_migrations (version bigint PRIMARY KEY);")
            .execute(&provisioner_pool)
            .await?;
        sqlx::raw_sql("CREATE TABLE public._two_bot_migrations (version bigint PRIMARY KEY);")
            .execute(&provisioner_pool)
            .await?;
        sqlx::raw_sql(include_str!("../../../sql/web_v1.sql"))
            .execute(&provisioner_pool)
            .await?;
        migrator_membership_scenarios(
            &admin,
            &provisioner_pool,
            &superuser_pool,
            &roles,
            &provisioner,
            &superuser,
            creation_self_grant,
        )
        .await
    }
    .await;
    provisioner_pool.close().await;
    superuser_pool.close().await;
    execute(&admin, format!("DROP DATABASE {name}"))
        .await
        .unwrap();
    for role in roles.iter().chain([&provisioner, &superuser]) {
        execute(&admin, format!("DROP ROLE IF EXISTS {role}"))
            .await
            .unwrap();
    }
    admin.close().await;
    setup.unwrap();
}

#[tokio::test]
async fn scratch_bootstrap_flow_from_staging_ledger() {
    let url = match std::env::var("TWO_ROLES_TEST_DATABASE_URL") {
        Ok(url) => url,
        Err(_) if std::env::var("GITHUB_ACTIONS").as_deref() == Ok("true") => TEST_URL.to_owned(),
        Err(_) => return,
    };
    let options = test_database::test_options(&url).expect("refusing non-test-container target");
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options.clone())
        .await
        .unwrap();
    let (name, roles) = names();
    let provisioner = format!("{name}_p");
    let migrator_login = format!("{name}_l");
    execute(
        &admin,
        format!("CREATE ROLE {provisioner} LOGIN CREATEROLE"),
    )
    .await
    .unwrap();
    execute(&admin, format!("CREATE ROLE {migrator_login} LOGIN"))
        .await
        .unwrap();
    execute(
        &admin,
        format!("CREATE DATABASE {name} OWNER {provisioner}"),
    )
    .await
    .unwrap();
    let provision_pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options.clone().username(&provisioner).database(&name))
        .await
        .unwrap();
    let all = migration_files();
    let mut ledger = 0usize;
    for (version, migration) in &all {
        if STAGING_LEDGER29.contains(version) {
            sqlx::raw_sql(sqlx::AssertSqlSafe(migration.clone()))
                .execute(&provision_pool)
                .await
                .unwrap();
            ledger += 1;
        }
    }
    require(ledger == STAGING_LEDGER29.len(), "29-state incomplete").unwrap();
    let (prior, _) = include_str!("../../../sql/web_v1.sql")
        .split_once("-- Voice heat contract 1.1: trailing 28 complete UTC days; all 168 cells.")
        .expect("heat publication suffix");
    sqlx::raw_sql(sqlx::AssertSqlSafe(prior))
        .execute(&provision_pool)
        .await
        .unwrap();
    sqlx::raw_sql("CREATE TABLE public._sqlx_migrations (version bigint PRIMARY KEY);")
        .execute(&provision_pool)
        .await
        .unwrap();
    sqlx::raw_sql("CREATE TABLE public._two_bot_migrations (version bigint PRIMARY KEY);")
        .execute(&provision_pool)
        .await
        .unwrap();
    let heat_absent: bool = sqlx::query_scalar(
        "SELECT to_regclass('public.voice_heat_hours') IS NULL
            AND to_regclass('web_v1.voice_heat') IS NULL",
    )
    .fetch_one(&provision_pool)
    .await
    .unwrap();
    assert!(heat_absent);
    let ledger_rows = STAGING_LEDGER29
        .iter()
        .map(|version| format!("({version})"))
        .collect::<Vec<_>>()
        .join(",");
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO public._sqlx_migrations (version) VALUES {ledger_rows}"
    )))
    .execute(&provision_pool)
    .await
    .unwrap();
    let error = execute(
        &provision_pool,
        isolated(
            &database_roles::plan_for_phase(database_roles::Phase::Full),
            &roles,
        ),
    )
    .await
    .expect_err("full plan must raise on absent relations");
    match error {
        sqlx::Error::Database(error) => {
            require(
                error.message().contains("missing relation"),
                "full plan failed without the strict raise",
            )
            .unwrap();
        }
        other => panic!("unexpected full-plan error: {other:?}"),
    }
    // The refused plan leaves this pooled connection inside an aborted BEGIN;
    // roll back before reuse or the next statement fails with 25P02.
    sqlx::raw_sql("ROLLBACK")
        .execute(&provision_pool)
        .await
        .unwrap();
    execute(
        &provision_pool,
        isolated(
            &database_roles::plan_for_phase(database_roles::Phase::Bootstrap),
            &roles,
        ),
    )
    .await
    .unwrap();
    cannot_set_role(&provision_pool, &roles[0]).await.unwrap();
    execute(&admin, format!("GRANT {} TO {migrator_login}", roles[0]))
        .await
        .unwrap();
    let migrator_role = roles[0].clone();
    let migrator_pool = PgPoolOptions::new()
        .max_connections(1)
        .after_connect(move |connection, _| {
            let role = migrator_role.clone();
            Box::pin(async move {
                sqlx::raw_sql(sqlx::AssertSqlSafe(format!("SET ROLE {role}")))
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect_with(options.clone().username(&migrator_login).database(&name))
        .await
        .unwrap();
    let mut pending = Vec::new();
    for (version, migration) in &all {
        if !STAGING_LEDGER29.contains(version) {
            execute(&migrator_pool, isolated(migration, &roles))
                .await
                .unwrap();
            pending.push(*version);
        }
    }
    require(!pending.is_empty(), "no pending migrations applied").unwrap();
    // A deploy starts the bot on these tables before anyone applies the plan again.
    for (role, may) in [(&roles[1], true), (&roles[3], false)] {
        let right: bool = sqlx::query_scalar(
            "SELECT bool_and(has_table_privilege($1::name, name, privilege) = $2)
             FROM unnest(ARRAY['public.retention_alerts', 'public.retention_purge_checks']) AS name,
                  unnest(ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE']) AS privilege",
        )
        .bind(role)
        .bind(may)
        .fetch_one(&migrator_pool)
        .await
        .unwrap();
        require(
            right,
            "0513 must grant the runtime both tables and the plan role none",
        )
        .unwrap();
    }
    two_bot_core::apply_web_contract(&migrator_pool)
        .await
        .unwrap();
    let pending_rows = pending
        .iter()
        .map(|version| format!("({version})"))
        .collect::<Vec<_>>()
        .join(",");
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO public._sqlx_migrations (version) VALUES {pending_rows}"
    )))
    .execute(&migrator_pool)
    .await
    .unwrap();
    for _ in 0..2 {
        execute(
            &provision_pool,
            isolated(
                &database_roles::plan_for_phase(database_roles::Phase::Full),
                &roles,
            ),
        )
        .await
        .unwrap();
        cannot_set_role(&provision_pool, &roles[0]).await.unwrap();
    }
    let scratch_admin = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options.database(&name))
        .await
        .unwrap();
    require(
        findings(&scratch_admin, &roles).await.unwrap().is_empty(),
        "bootstrap flow drifted",
    )
    .unwrap();
    let reader = runtime_role_pool(&scratch_admin, &roles[2]).await.unwrap();
    let initial_cells: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM web_v1.voice_heat
         WHERE source = 'insufficient' AND avg_in_voice IS NULL AND coverage = 0",
    )
    .fetch_one(&reader)
    .await
    .unwrap();
    assert_eq!(initial_cells, 168);
    reader.close().await;
    provision_pool.close().await;
    migrator_pool.close().await;
    scratch_admin.close().await;
    execute(&admin, format!("DROP DATABASE {name}"))
        .await
        .unwrap();
    for role in roles.iter().chain([&provisioner, &migrator_login]) {
        execute(&admin, format!("DROP ROLE IF EXISTS {role}"))
            .await
            .unwrap();
    }
    admin.close().await;
}

#[tokio::test]
async fn scratch_database_enforces_roles_and_detects_drift() {
    let url = match std::env::var("TWO_ROLES_TEST_DATABASE_URL") {
        Ok(url) => url,
        Err(_) if std::env::var("GITHUB_ACTIONS").as_deref() == Ok("true") => TEST_URL.to_owned(),
        Err(_) => return,
    };
    let options = test_database::test_options(&url).expect("refusing non-test-container target");
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options.clone())
        .await
        .unwrap();
    let (name, roles) = names();
    execute(&admin, format!("CREATE DATABASE {name}"))
        .await
        .unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options.database(&name))
        .await
        .unwrap();
    let result = exercise(&pool, &roles).await;
    pool.close().await;
    execute(&admin, format!("DROP DATABASE {name}"))
        .await
        .unwrap();
    for role in &roles {
        execute(&admin, format!("DROP ROLE IF EXISTS {role}"))
            .await
            .unwrap();
    }
    admin.close().await;
    result.unwrap();
}
