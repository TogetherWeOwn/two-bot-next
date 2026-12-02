//! Full-schema erasure acceptance, only on the guarded disposable test service.

use sqlx::PgPool;
use two_bot_core::member_moderation_store::{PgMemberModerationStore, WarningHistoryEntry};
use two_bot_core::{ChannelAuditRow, ChannelClaim, ChannelModerationStore};
use two_bot_cutover::member_erasure::{erase_member, plan, schema_gaps, ErasureMode};
use two_bot_testsupport::TestDatabase;

const GUILD: &str = "1545644954272137297";
const USER: &str = "123456789012345678";
const OTHER: &str = "123456789012345679";
const ACTOR: &str = "fixture-privacy-operator";

async fn database() -> Option<TestDatabase> {
    let url = match std::env::var("TWO_TEST_DATABASE_URL") {
        Ok(url) => url,
        Err(_) => {
            assert_ne!(
                std::env::var("GITHUB_ACTIONS").as_deref(),
                Ok("true"),
                "CI must configure the member-erasure database suite"
            );
            eprintln!("SKIP member-erasure integration: TWO_TEST_DATABASE_URL not set");
            return None;
        }
    };
    Some(
        TestDatabase::create(&url, &sqlx::migrate!("./migrations"))
            .await
            .unwrap(),
    )
}

async fn seed(pool: &PgPool) {
    sqlx::raw_sql(include_str!("fixtures/member_erasure.sql"))
        .execute(pool)
        .await
        .unwrap();
}

async fn snapshot(pool: &PgPool, table: &str) -> Vec<String> {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT to_jsonb(t)::text FROM {table} t ORDER BY to_jsonb(t)::text"
    )))
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn audit_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM member_erasure_audit")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn warning_history_projects_bounded_metadata_and_respects_erasure() {
    let Some(db) = database().await else { return };
    sqlx::raw_sql(include_str!("fixtures/warning_history.sql"))
        .execute(db.pool())
        .await
        .unwrap();
    let guild = "100000000000000011";
    let foreign = "100000000000000012";
    let target = "100000000000000021";
    let other_target = "100000000000000022";
    let recorder = "100000000000000031";
    let store = PgMemberModerationStore::new(db.pool().clone(), guild);
    let foreign_store = PgMemberModerationStore::new(db.pool().clone(), foreign);
    let before = snapshot(db.pool(), "moderation_warnings").await;

    let first = store.warning_history(guild, target, None).await.unwrap();
    let newest = WarningHistoryEntry {
        reference: "W-55027ec5889226ab1d57ecf2ee95ce7b1f925f493d3a0e48710a457f2c6459a0".into(),
        recorded_at_utc: "2026-10-01T00:00:00.123456Z".into(),
        recorder_id: Some(100000000000000031),
    };
    assert_eq!(first.entries.len(), 5);
    assert_eq!(first.entries[0], newest);
    assert_eq!(
        first
            .entries
            .iter()
            .map(|row| row.recorder_id)
            .collect::<Vec<_>>(),
        [Some(100000000000000031), None, None, Some(u64::MAX), None]
    );
    let cursor = first.next.as_ref().unwrap();
    let second = store
        .warning_history(guild, target, Some(cursor))
        .await
        .unwrap();
    assert_eq!(second.entries.len(), 2);
    assert_eq!(
        second.entries[0].reference,
        "W-65841c30bab70f434a5cbd29d4fa1f9ed5666f71b6721463b9a2eeba4c224455"
    );
    assert_eq!(
        second.entries[1].reference,
        "W-85563c1d7f13569ecad0ea6a3a31e0beb572fe6f8c0001571bcb38172034c867"
    );
    assert!(second.next.is_none());
    assert!(store.warning_history(foreign, target, None).await.is_err());
    assert!(foreign_store
        .warning_history(foreign, target, Some(cursor))
        .await
        .is_err());
    assert!(store
        .warning_history(guild, other_target, Some(cursor))
        .await
        .is_err());
    assert!(store.warning_history(guild, "021", None).await.is_err());
    assert!(store
        .warning_history(guild, "100000000000000023", None)
        .await
        .unwrap()
        .entries
        .is_empty());
    for malformed_target in ["100000000000000024", "100000000000000025"] {
        assert!(store
            .warning_history(guild, malformed_target, None)
            .await
            .is_err());
    }
    assert_eq!(snapshot(db.pool(), "moderation_warnings").await, before);
    assert_eq!(audit_count(db.pool()).await, 0);

    let mode = ErasureMode::Execute { actor: ACTOR };
    erase_member(db.pool(), guild, recorder, mode)
        .await
        .unwrap();
    let after_actor = store.warning_history(guild, target, None).await.unwrap();
    assert_eq!(&after_actor.entries[..4], &first.entries[1..]);
    assert_eq!(after_actor.entries[4], second.entries[0]);

    erase_member(db.pool(), guild, target, mode).await.unwrap();
    for subject in [target, other_target] {
        assert!(store
            .warning_history(guild, subject, None)
            .await
            .unwrap()
            .entries
            .is_empty());
    }
    assert!(store
        .warning_history(guild, target, Some(cursor))
        .await
        .unwrap()
        .entries
        .is_empty());
    let surviving = foreign_store
        .warning_history(foreign, target, None)
        .await
        .unwrap();
    assert_eq!(surviving.entries.len(), 1);
    assert_eq!(surviving.entries[0].recorder_id, newest.recorder_id);
    assert_eq!(audit_count(db.pool()).await, 2);
    db.close().await.unwrap();
}

#[tokio::test]
async fn music_member_schema_is_minimal_and_naming_defaults_off() {
    let Some(db) = database().await else { return };
    let columns: Vec<(String, String, String, bool)> = sqlx::query_as(
        "SELECT table_name::text, column_name::text, data_type::text, is_nullable = 'NO'
         FROM information_schema.columns
         WHERE table_schema = 'public'
           AND table_name IN ('music_favorites', 'music_member_erasure_fences', 'music_member_settings')
         ORDER BY table_name, ordinal_position",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert_eq!(
        columns
            .iter()
            .map(|(table, name, ty, required)| (
                table.as_str(),
                name.as_str(),
                ty.as_str(),
                *required
            ))
            .collect::<Vec<_>>(),
        [
            ("music_favorites", "guild_id", "text", true),
            ("music_favorites", "member_user_id", "text", true),
            ("music_favorites", "recording_mbid", "uuid", true),
            ("music_favorites", "id", "bigint", true),
            ("music_member_erasure_fences", "guild_id", "text", true),
            ("music_member_erasure_fences", "member_key", "bytea", true),
            (
                "music_member_erasure_fences",
                "fenced_at",
                "timestamp with time zone",
                true
            ),
            ("music_member_settings", "guild_id", "text", true),
            ("music_member_settings", "member_user_id", "text", true),
            ("music_member_settings", "show_name", "boolean", true),
        ]
    );
    let show_name: bool = sqlx::query_scalar(
        "INSERT INTO music_member_settings (guild_id, member_user_id)
         VALUES ($1, $2) RETURNING show_name",
    )
    .bind(GUILD)
    .bind(USER)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert!(!show_name);
    let keys: Vec<String> = sqlx::query_scalar(
        "SELECT pg_get_constraintdef(oid) FROM pg_constraint
         WHERE conrelid IN ('music_favorites'::regclass, 'music_member_erasure_fences'::regclass,
                            'music_member_settings'::regclass) AND contype IN ('p', 'u')
         ORDER BY conrelid::regclass::text, contype",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert_eq!(
        keys,
        [
            "PRIMARY KEY (id)",
            "UNIQUE (guild_id, member_user_id, recording_mbid)",
            "PRIMARY KEY (guild_id, member_key)",
            "PRIMARY KEY (guild_id, member_user_id)",
        ]
    );
    let error = sqlx::query(
        "INSERT INTO music_member_erasure_fences VALUES ($1, decode('01', 'hex'), now())",
    )
    .bind(GUILD)
    .execute(db.pool())
    .await
    .unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("23514")
    );
    let manifest = plan();
    assert!(manifest.allowlist.iter().any(|entry| {
        entry.table == "music_member_erasure_fences" && entry.column == "member_key"
    }));
    assert!(!manifest
        .tables
        .iter()
        .any(|entry| entry.table == "music_member_erasure_fences"));
    db.close().await.unwrap();
}

#[tokio::test]
async fn migrated_schema_requires_every_member_column_and_detects_a_new_migration() {
    let Some(db) = database().await else { return };
    let mut conn = db.pool().acquire().await.unwrap();
    assert!(schema_gaps(&mut conn).await.unwrap().is_empty());
    sqlx::query("ALTER TABLE members ADD COLUMN recipient_user_id TEXT")
        .execute(&mut *conn)
        .await
        .unwrap();
    sqlx::query("CREATE TABLE privacy_tripwire (guild_id TEXT, observer_user_id TEXT)")
        .execute(&mut *conn)
        .await
        .unwrap();
    let gaps = schema_gaps(&mut conn).await.unwrap();
    assert!(gaps
        .iter()
        .any(|gap| gap.contains("members.recipient_user_id")));
    assert!(gaps
        .iter()
        .any(|gap| gap.contains("privacy_tripwire.observer_user_id")));
    drop(conn);
    for mode in [ErasureMode::DryRun, ErasureMode::Execute { actor: ACTOR }] {
        assert!(erase_member(db.pool(), GUILD, USER, mode).await.is_err());
    }
    assert_eq!(audit_count(db.pool()).await, 0);
    db.close().await.unwrap();
}

#[tokio::test]
async fn holder_id_only_fixture_refuses_both_modes_without_data_or_audit_changes() {
    let Some(db) = database().await else { return };
    seed(db.pool()).await;
    sqlx::query(
        "INSERT INTO admin_api_tokens
         (token_id, secret_hash, scopes, guild_ids, issued_at, expires_at, holder_id, holder_kind)
         VALUES ('adm_0000000000000001', repeat('0', 64), '{read}', ARRAY[1545644954272137297]::bigint[],
                 '2026-10-01T00:00:00Z', '2026-10-02T00:00:00Z', $1, 'human')",
    )
    .bind(USER)
    .execute(db.pool())
    .await
    .unwrap();
    let mut conn = db.pool().acquire().await.unwrap();
    assert!(schema_gaps(&mut conn).await.unwrap().is_empty());
    drop(conn);
    let counts = erase_member(db.pool(), GUILD, USER, ErasureMode::DryRun)
        .await
        .unwrap();
    assert!(counts.iter().any(|count| count.rows > 0));
    assert_eq!(audit_count(db.pool()).await, 0);
    sqlx::query(
        "INSERT INTO member_erasure_audit (actor, erased_at)
         VALUES ('fixture-prior-receipt', '2026-10-01T00:00:00Z')",
    )
    .execute(db.pool())
    .await
    .unwrap();
    // No other identity alias or unsettled replay guard can mask holder_id.
    sqlx::query(
        "CREATE TABLE privacy_holder_tripwire (guild_id TEXT, holder_id TEXT, payload TEXT)",
    )
    .execute(db.pool())
    .await
    .unwrap();
    sqlx::query("INSERT INTO privacy_holder_tripwire VALUES ($1, $2, 'must survive refusal')")
        .bind(GUILD)
        .bind(USER)
        .execute(db.pool())
        .await
        .unwrap();
    let mut conn = db.pool().acquire().await.unwrap();
    assert_eq!(
        schema_gaps(&mut conn).await.unwrap(),
        vec!["uncovered identity: privacy_holder_tripwire.holder_id".to_owned()]
    );
    drop(conn);
    let mut before = Vec::new();
    for table in plan()
        .tables
        .iter()
        .map(|entry| entry.table.as_str())
        .chain([
            "privacy_holder_tripwire",
            "admin_api_tokens",
            "member_erasure_audit",
        ])
    {
        before.push((table.to_owned(), snapshot(db.pool(), table).await));
    }
    for mode in [ErasureMode::DryRun, ErasureMode::Execute { actor: ACTOR }] {
        let error = erase_member(db.pool(), GUILD, USER, mode)
            .await
            .unwrap_err();
        assert!(
            matches!(error, sqlx::Error::InvalidArgument(ref message)
                if message == "erasure schema coverage incomplete"),
            "the holder-only schema gap must be the refusal reason: {error}"
        );
        for (table, rows) in &before {
            assert_eq!(snapshot(db.pool(), table).await, *rows, "{table} changed");
        }
        assert_eq!(audit_count(db.pool()).await, 1);
    }
    sqlx::query("DROP TABLE privacy_holder_tripwire")
        .execute(db.pool())
        .await
        .unwrap();
    let mut conn = db.pool().acquire().await.unwrap();
    assert!(schema_gaps(&mut conn).await.unwrap().is_empty());
    drop(conn);
    assert_eq!(
        erase_member(db.pool(), GUILD, USER, ErasureMode::DryRun)
            .await
            .unwrap(),
        counts
    );
    assert_eq!(
        erase_member(
            db.pool(),
            GUILD,
            USER,
            ErasureMode::Execute { actor: ACTOR }
        )
        .await
        .unwrap(),
        counts
    );
    assert_eq!(snapshot(db.pool(), "admin_api_tokens").await.len(), 1);
    assert_eq!(audit_count(db.pool()).await, 2);
    db.close().await.unwrap();
}

#[tokio::test]
async fn dry_run_execute_counts_scope_survivors_and_second_run_zero() {
    let Some(db) = database().await else { return };
    seed(db.pool()).await;
    let plan = plan();
    let mut untouched = Vec::new();
    for entry in &plan.tables {
        let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT to_jsonb({})::text FROM {} WHERE NOT COALESCE(({}), false) ORDER BY to_jsonb({})::text",
            entry.table, entry.table, entry.predicate, entry.table
        )))
        .bind(GUILD).bind(USER).fetch_all(db.pool()).await.unwrap();
        // The other member and both members in the other guild survive.
        // event_store seeds five rows per member: one presence row binding
        // user_id plus three S8 rows (actor-only, target-only, user-only)
        // plus one S7 invite row binding inviter_id only, so each erasure
        // predicate branch is exercised independently.
        let expected_survivors = if entry.table == "event_store" { 15 } else { 3 };
        assert_eq!(
            rows.len(),
            expected_survivors,
            "{} fixture must seed both guilds/members",
            entry.table
        );
        untouched.push(rows);
    }
    let mut exceptions = Vec::new();
    for table in [
        "guild_settings",
        "guild_settings_audit",
        "audit_kill_switch",
    ] {
        exceptions.push((table, snapshot(db.pool(), table).await));
    }
    let before = erase_member(db.pool(), GUILD, USER, ErasureMode::DryRun)
        .await
        .unwrap();
    assert_eq!(before.len(), plan.tables.len());
    for row in &before {
        let expected = if row.table == "event_store" { 5 } else { 1 };
        assert_eq!(row.rows, expected, "{} dry-run count", row.table);
    }
    assert_eq!(audit_count(db.pool()).await, 0);
    assert_eq!(
        before,
        erase_member(db.pool(), GUILD, USER, ErasureMode::DryRun)
            .await
            .unwrap()
    );
    let deleted = erase_member(
        db.pool(),
        GUILD,
        USER,
        ErasureMode::Execute { actor: ACTOR },
    )
    .await
    .unwrap();
    assert_eq!(deleted, before);
    for (entry, expected) in plan.tables.iter().zip(untouched) {
        assert_eq!(
            snapshot(db.pool(), &entry.table).await,
            expected,
            "{} survivors changed",
            entry.table
        );
    }
    for (table, expected) in exceptions {
        assert_eq!(
            snapshot(db.pool(), table).await,
            expected,
            "{table} safety exception changed"
        );
    }
    assert!(erase_member(db.pool(), GUILD, USER, ErasureMode::DryRun)
        .await
        .unwrap()
        .iter()
        .all(|row| row.rows == 0));
    let second = erase_member(
        db.pool(),
        GUILD,
        USER,
        ErasureMode::Execute { actor: ACTOR },
    )
    .await
    .unwrap();
    assert!(second.iter().all(|row| row.rows == 0));
    assert_eq!(audit_count(db.pool()).await, 2);
    let audits = snapshot(db.pool(), "member_erasure_audit").await;
    for audit in audits {
        let json: serde_json::Value = serde_json::from_str(&audit).unwrap();
        assert_eq!(json.as_object().unwrap().len(), 2);
        assert_eq!(json["actor"], ACTOR);
        assert!(!audit.contains(USER) && !audit.contains(GUILD) && !audit.contains(OTHER));
    }
    db.close().await.unwrap();
}

#[tokio::test]
async fn unresolved_side_effect_guards_refuse_without_deleting_any_rows() {
    let Some(db) = database().await else { return };
    seed(db.pool()).await;
    sqlx::query("UPDATE internal_idempotency SET state = 'unknown', response_code = NULL,
        http_status = NULL, resource_id = NULL, affected = NULL WHERE guild_id = $1 AND actor_id = $2")
        .bind(GUILD).bind(USER).execute(db.pool()).await.unwrap();
    let before = erase_member(db.pool(), GUILD, USER, ErasureMode::DryRun)
        .await
        .unwrap();
    assert!(erase_member(
        db.pool(),
        GUILD,
        USER,
        ErasureMode::Execute { actor: ACTOR }
    )
    .await
    .is_err());
    assert_eq!(
        before,
        erase_member(db.pool(), GUILD, USER, ErasureMode::DryRun)
            .await
            .unwrap()
    );
    assert_eq!(audit_count(db.pool()).await, 0);
    sqlx::query("UPDATE internal_idempotency SET state = 'completed', response_code = 'success',
        http_status = 200, resource_id = actor_id, affected = 1 WHERE guild_id = $1 AND actor_id = $2")
        .bind(GUILD).bind(USER).execute(db.pool()).await.unwrap();
    sqlx::query("UPDATE moderation_idempotency SET state = 'in_flight' WHERE guild_id = $1")
        .bind(GUILD)
        .execute(db.pool())
        .await
        .unwrap();
    assert!(erase_member(
        db.pool(),
        GUILD,
        USER,
        ErasureMode::Execute { actor: ACTOR }
    )
    .await
    .is_err());
    assert_eq!(
        before,
        erase_member(db.pool(), GUILD, USER, ErasureMode::DryRun)
            .await
            .unwrap()
    );
    assert_eq!(audit_count(db.pool()).await, 0);
    sqlx::query("UPDATE moderation_idempotency SET state = 'done' WHERE guild_id = $1")
        .bind(GUILD)
        .execute(db.pool())
        .await
        .unwrap();
    for state in ["containing", "uncertain"] {
        sqlx::query(
            "UPDATE containment_incidents SET state = $3 WHERE guild_id = $1 AND executor_id = $2",
        )
        .bind(GUILD)
        .bind(USER)
        .bind(state)
        .execute(db.pool())
        .await
        .unwrap();
        assert!(
            erase_member(
                db.pool(),
                GUILD,
                USER,
                ErasureMode::Execute { actor: ACTOR }
            )
            .await
            .is_err(),
            "{state} incident must refuse erasure"
        );
        assert_eq!(audit_count(db.pool()).await, 0);
    }
    db.close().await.unwrap();
}

#[tokio::test]
async fn unsettled_automod_delivery_claims_refuse_erasure() {
    let Some(db) = database().await else { return };
    seed(db.pool()).await;
    let before = erase_member(db.pool(), GUILD, USER, ErasureMode::DryRun)
        .await
        .unwrap();
    assert_eq!(
        before
            .iter()
            .find(|row| row.table == "automod_delivery_claims")
            .unwrap()
            .rows,
        1
    );
    // Started-but-uncertain: no recorded outcome, so a retry must stay blocked.
    sqlx::query("UPDATE automod_delivery_claims SET result_json = NULL, completed_at = NULL WHERE guild_id = $1 AND matched_author_id = $2")
        .bind(GUILD).bind(USER).execute(db.pool()).await.unwrap();
    assert!(erase_member(
        db.pool(),
        GUILD,
        USER,
        ErasureMode::Execute { actor: ACTOR }
    )
    .await
    .is_err());
    assert_eq!(audit_count(db.pool()).await, 0);
    assert_eq!(
        before,
        erase_member(db.pool(), GUILD, USER, ErasureMode::DryRun)
            .await
            .unwrap()
    );
    // Another member's unsettled claim does not block this member's erasure.
    sqlx::query("UPDATE automod_delivery_claims SET result_json = '{}'::jsonb, completed_at = now() WHERE guild_id = $1 AND matched_author_id = $2")
        .bind(GUILD).bind(USER).execute(db.pool()).await.unwrap();
    sqlx::query("UPDATE automod_delivery_claims SET result_json = NULL, completed_at = NULL WHERE guild_id = $1 AND matched_author_id = $2")
        .bind(GUILD).bind(OTHER).execute(db.pool()).await.unwrap();
    assert_eq!(
        erase_member(
            db.pool(),
            GUILD,
            USER,
            ErasureMode::Execute { actor: ACTOR }
        )
        .await
        .unwrap(),
        before
    );
    db.close().await.unwrap();
}

#[tokio::test]
async fn unresolved_self_role_effects_and_active_claims_refuse_erasure() {
    let Some(db) = database().await else { return };
    seed(db.pool()).await;
    let before = erase_member(db.pool(), GUILD, USER, ErasureMode::DryRun)
        .await
        .unwrap();
    for assignment in [
        "outcome = 'processing'",
        "unresolved_added_role_ids = '[\"999999999999999999\"]'",
        "unresolved_removed_role_ids = '[\"999999999999999999\"]'",
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE self_role_audit SET {assignment} WHERE guild_id = $1 AND member_id = $2"
        )))
        .bind(GUILD)
        .bind(USER)
        .execute(db.pool())
        .await
        .unwrap();
        assert!(erase_member(
            db.pool(),
            GUILD,
            USER,
            ErasureMode::Execute { actor: ACTOR }
        )
        .await
        .is_err());
        assert_eq!(audit_count(db.pool()).await, 0);
        assert_eq!(
            before,
            erase_member(db.pool(), GUILD, USER, ErasureMode::DryRun)
                .await
                .unwrap()
        );
        sqlx::query("UPDATE self_role_audit SET outcome = 'assigned', unresolved_added_role_ids = '[]', unresolved_removed_role_ids = '[]' WHERE guild_id = $1 AND member_id = $2")
            .bind(GUILD).bind(USER).execute(db.pool()).await.unwrap();
    }
    sqlx::query("UPDATE self_role_panel_claims SET processing_expires_at = now() + interval '1 hour' WHERE guild_id = $1 AND member_id = $2")
        .bind(GUILD).bind(USER).execute(db.pool()).await.unwrap();
    assert!(erase_member(
        db.pool(),
        GUILD,
        USER,
        ErasureMode::Execute { actor: ACTOR }
    )
    .await
    .is_err());
    assert_eq!(audit_count(db.pool()).await, 0);
    assert_eq!(
        before,
        erase_member(db.pool(), GUILD, USER, ErasureMode::DryRun)
            .await
            .unwrap()
    );
    db.close().await.unwrap();
}

#[tokio::test]
async fn audit_failure_rolls_back_the_entire_erasure() {
    let Some(db) = database().await else { return };
    seed(db.pool()).await;
    sqlx::raw_sql(
        "CREATE FUNCTION reject_erasure_receipt() RETURNS trigger AS $$ BEGIN
        RAISE EXCEPTION 'fixture receipt unavailable'; END $$ LANGUAGE plpgsql;
        CREATE TRIGGER reject_erasure_receipt BEFORE INSERT ON member_erasure_audit
        FOR EACH ROW EXECUTE FUNCTION reject_erasure_receipt();",
    )
    .execute(db.pool())
    .await
    .unwrap();
    let before = erase_member(db.pool(), GUILD, USER, ErasureMode::DryRun)
        .await
        .unwrap();
    let mut snapshots = Vec::new();
    for entry in &plan().tables {
        snapshots.push(snapshot(db.pool(), &entry.table).await);
    }
    assert!(erase_member(
        db.pool(),
        GUILD,
        USER,
        ErasureMode::Execute { actor: ACTOR }
    )
    .await
    .is_err());
    assert_eq!(
        before,
        erase_member(db.pool(), GUILD, USER, ErasureMode::DryRun)
            .await
            .unwrap()
    );
    for (entry, expected) in plan().tables.iter().zip(snapshots) {
        assert_eq!(snapshot(db.pool(), &entry.table).await, expected);
    }
    assert_eq!(audit_count(db.pool()).await, 0);
    db.close().await.unwrap();
}

#[tokio::test]
async fn nested_inviter_session_keys_and_owned_children_are_included() {
    let Some(db) = database().await else { return };
    seed(db.pool()).await;
    sqlx::query("INSERT INTO events (event_type, member_id, guild_id, occurred_at, source, metadata, idempotency_key)
        VALUES ('member_join', $3, $1, now(), 'fixture',
        '{\"nested\":{\"inviterId\":\"' || $2 || '\"}}', 'opaque-extra')")
        .bind(GUILD).bind(USER).bind(OTHER).execute(db.pool()).await.unwrap();
    sqlx::query("UPDATE community_facts SET actor_id = NULL, metadata = 'malformed session=' || $1 || ':' || $2,
        source_event_id = 'opaque-source', idempotency_key = 'opaque-key' WHERE guild_id = $1 AND actor_id = $2")
        .bind(GUILD).bind(USER).execute(db.pool()).await.unwrap();
    // Erasing a creator removes post-owned signups too, even if their subject
    // differs. The other member's separate post and other-guild rows survive.
    sqlx::query(
        "INSERT INTO lfg_signups (lfg_id, user_id, role_key, joined_at)
        VALUES ($1 || ':' || $2, $3, 'tank', now())",
    )
    .bind(GUILD)
    .bind(USER)
    .bind(OTHER)
    .execute(db.pool())
    .await
    .unwrap();
    let before = erase_member(db.pool(), GUILD, USER, ErasureMode::DryRun)
        .await
        .unwrap();
    for table in ["events", "lfg_signups"] {
        assert_eq!(
            before.iter().find(|row| row.table == table).unwrap().rows,
            2
        );
    }
    assert_eq!(
        erase_member(
            db.pool(),
            GUILD,
            USER,
            ErasureMode::Execute { actor: ACTOR }
        )
        .await
        .unwrap(),
        before
    );
    assert!(erase_member(db.pool(), GUILD, USER, ErasureMode::DryRun)
        .await
        .unwrap()
        .iter()
        .all(|row| row.rows == 0));
    assert_eq!(snapshot(db.pool(), "events").await.len(), 3);
    assert_eq!(snapshot(db.pool(), "community_facts").await.len(), 3);
    assert_eq!(snapshot(db.pool(), "lfg_signups").await.len(), 3);
    db.close().await.unwrap();
}

/// A recorded host check-in names the checked-in member in the audit row's
/// `target_key` while the acting host stays the `actor_id`, so member
/// erasure must match the target key too: erasing the checked-in member
/// removes the row even though its actor (the host) differs.
#[tokio::test]
async fn checkin_audit_target_key_namesake_is_erased() {
    let Some(db) = database().await else { return };
    seed(db.pool()).await;
    // On-behalf host check-in of USER: actor OTHER, member USER in the
    // target key, seeded through the same constructor the handler uses.
    let audit = two_bot_core::RsvpAudit::for_checkin(
        "checkin:erase-target",
        GUILD,
        OTHER,
        "1546451670500642999:2026-09-30",
        USER,
        "2026-10-01T00:00:00.000Z",
    );
    assert!(
        two_bot_core::write_audit(db.pool(), &audit).await.unwrap(),
        "check-in audit row seeds"
    );
    let before = erase_member(db.pool(), GUILD, USER, ErasureMode::DryRun)
        .await
        .unwrap();
    assert_eq!(
        before
            .iter()
            .find(|row| row.table == "announcements_audit_log")
            .unwrap()
            .rows,
        2
    );
    assert_eq!(
        erase_member(
            db.pool(),
            GUILD,
            USER,
            ErasureMode::Execute { actor: ACTOR }
        )
        .await
        .unwrap(),
        before
    );
    let remaining: Vec<String> =
        sqlx::query_scalar("SELECT id FROM announcements_audit_log WHERE guild_id = $1")
            .bind(GUILD)
            .fetch_all(db.pool())
            .await
            .unwrap();
    assert_eq!(
        remaining,
        [format!("{GUILD}:{OTHER}")],
        "only the other member's row survives"
    );
    db.close().await.unwrap();
}

/// An operator-released request never had its Discord effect proven. Its ledger
/// row is the only thing that makes a delayed delivery of the old key refuse
/// instead of claiming afresh and repeating the mutation, so no erasure may
/// remove it, whether the member is the operator or the original actor.
#[tokio::test]
async fn operator_released_request_survives_operator_and_actor_erasure_as_replay_fence() {
    const CHANNEL: &str = "999999999999999991";
    const KEY: &str = "wedged-original-key";
    const ORIGINAL_HASH: &str = "sensitive-original-actor-hash";
    const TIME: &str = "2026-10-04T00:00:00.000Z";
    let Some(db) = database().await else { return };
    let store = ChannelModerationStore::from_pool(db.pool().clone());
    let ChannelClaim::Claimed { ticket } = store
        .claim(GUILD, KEY, "moderation.lockdown", ORIGINAL_HASH, TIME)
        .await
        .unwrap()
    else {
        panic!("expected a new claim");
    };
    assert!(store.claim_channel(&ticket, CHANNEL).await.unwrap());
    // The original actor's audit is selected by member ID, the operator's by
    // actor ID; the shared ledger row is reachable through either audit key.
    sqlx::query(
        "INSERT INTO moderation_audit
           (request_id, guild_id, actor_id, action, target_id, channel_id, reason, outcome,
            idempotency_key, metadata_json, created_at)
         VALUES ('original-request', $1, $2, 'moderation.lockdown', NULL, $3, 'fixture',
                 'in_progress', $4, '{}', '2026-10-04T00:00:00Z')",
    )
    .bind(GUILD)
    .bind(USER)
    .bind(CHANNEL)
    .bind(KEY)
    .execute(db.pool())
    .await
    .unwrap();
    let inspection = store
        .inspect_channel_lane(GUILD, CHANNEL, KEY)
        .await
        .unwrap()
        .unwrap();
    store
        .force_release_channel_lane(&inspection, OTHER, "REST settled; channel reconciled")
        .await
        .unwrap()
        .unwrap();

    for (erased, audit_actor) in [(OTHER, "operator"), (USER, "original actor")] {
        let dry = erase_member(db.pool(), GUILD, erased, ErasureMode::DryRun)
            .await
            .unwrap();
        let rows = |table: &str| dry.iter().find(|row| row.table == table).unwrap().rows;
        assert_eq!(
            rows("moderation_idempotency"),
            0,
            "{audit_actor} dry run must not select the replay fence"
        );
        assert_eq!(rows("moderation_audit"), 1, "{audit_actor} audit is erased");
        erase_member(
            db.pool(),
            GUILD,
            erased,
            ErasureMode::Execute { actor: ACTOR },
        )
        .await
        .unwrap_or_else(|error| panic!("{audit_actor} erasure must not be refused: {error}"));
        let audits: i64 =
            sqlx::query_scalar("SELECT count(*) FROM moderation_audit WHERE actor_id = $1")
                .bind(erased)
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(audits, 0, "{audit_actor} personal audit data must be gone");
        let fence: (String, Option<String>, String, String) = sqlx::query_as(
            "SELECT state, outcome, request_hash, claim_token FROM moderation_idempotency
              WHERE guild_id = $1 AND idempotency_key = $2",
        )
        .bind(GUILD)
        .bind(KEY)
        .fetch_one(db.pool())
        .await
        .unwrap_or_else(|_| panic!("{audit_actor} erasure deleted the replay fence"));
        assert_eq!(
            fence,
            (
                "done".to_owned(),
                Some("operator_released".to_owned()),
                "operator_released".to_owned(),
                "operator_released".to_owned(),
            )
        );
        assert_eq!(
            store
                .claim(GUILD, KEY, "moderation.lockdown", ORIGINAL_HASH, TIME)
                .await
                .unwrap(),
            ChannelClaim::Mismatch,
            "the retired key must fail closed after {audit_actor} erasure"
        );
        assert_eq!(
            store
                .claim(
                    GUILD,
                    KEY,
                    "moderation.lockdown",
                    "different-content-hash",
                    TIME
                )
                .await
                .unwrap(),
            ChannelClaim::Mismatch,
            "different content under the retired key must not be reported as replay"
        );
    }
    // The released lane stays free for a new request on the same channel.
    let ChannelClaim::Claimed { ticket } = store
        .claim(GUILD, "next-attempt", "moderation.unlock", "hash", TIME)
        .await
        .unwrap()
    else {
        panic!("a new key must claim");
    };
    assert!(store.claim_channel(&ticket, CHANNEL).await.unwrap());
    db.close().await.unwrap();
}

#[tokio::test]
async fn member_snowflake_in_moderation_key_blocks_unresolved_erasure_then_erases_settled_row() {
    const CHANNEL: &str = "999999999999999991";
    const KEY: &str = USER;
    const TIME: &str = "2026-10-04T00:00:00.000Z";
    let Some(db) = database().await else { return };
    let store = ChannelModerationStore::from_pool(db.pool().clone());
    let ChannelClaim::Claimed { ticket } = store
        .claim(GUILD, KEY, "moderation.lockdown", "actor-hash", TIME)
        .await
        .unwrap()
    else {
        panic!("expected a new claim");
    };

    let dry = erase_member(db.pool(), GUILD, USER, ErasureMode::DryRun)
        .await
        .unwrap();
    let rows = |table: &str| dry.iter().find(|row| row.table == table).unwrap().rows;
    assert_eq!(rows("moderation_idempotency"), 1);
    assert_eq!(rows("moderation_audit"), 0);
    assert!(erase_member(
        db.pool(),
        GUILD,
        USER,
        ErasureMode::Execute { actor: ACTOR },
    )
    .await
    .is_err());
    assert_eq!(
        dry,
        erase_member(db.pool(), GUILD, USER, ErasureMode::DryRun)
            .await
            .unwrap()
    );

    let audit = ChannelAuditRow {
        request_id: "member-key-request".to_owned(),
        guild_id: GUILD.to_owned(),
        actor_id: OTHER.to_owned(),
        action: "moderation.lockdown".to_owned(),
        channel_id: Some(CHANNEL.to_owned()),
        reason: "ordinary completion".to_owned(),
        outcome: "locked_down".to_owned(),
        idempotency_key: KEY.to_owned(),
        metadata_json: "{}".to_owned(),
        created_at: TIME.to_owned(),
    };
    assert!(store
        .finish(&ticket, &audit, r#"{"outcome":"locked_down"}"#, None)
        .await
        .unwrap());
    let dry = erase_member(db.pool(), GUILD, USER, ErasureMode::DryRun)
        .await
        .unwrap();
    let rows = |table: &str| dry.iter().find(|row| row.table == table).unwrap().rows;
    assert_eq!(rows("moderation_idempotency"), 1);
    assert_eq!(rows("moderation_audit"), 1);
    assert_eq!(
        erase_member(
            db.pool(),
            GUILD,
            USER,
            ErasureMode::Execute { actor: ACTOR },
        )
        .await
        .unwrap(),
        dry
    );
    let ledger_rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM moderation_idempotency WHERE guild_id = $1 AND idempotency_key = $2",
    )
    .bind(GUILD)
    .bind(KEY)
    .fetch_one(db.pool())
    .await
    .unwrap();
    let audit_rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM moderation_audit WHERE guild_id = $1 AND idempotency_key = $2",
    )
    .bind(GUILD)
    .bind(KEY)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(ledger_rows, 0);
    assert_eq!(audit_rows, 0);
    db.close().await.unwrap();
}

#[tokio::test]
async fn settled_moderation_ledger_linked_by_audit_reason_is_erased() {
    const CHANNEL: &str = "999999999999999991";
    const KEY: &str = "reason-linked-key";
    const TIME: &str = "2026-10-04T00:00:00.000Z";
    let Some(db) = database().await else { return };
    let store = ChannelModerationStore::from_pool(db.pool().clone());
    let ChannelClaim::Claimed { ticket } = store
        .claim(GUILD, KEY, "moderation.lockdown", "actor-hash", TIME)
        .await
        .unwrap()
    else {
        panic!("expected a new claim");
    };
    let audit = ChannelAuditRow {
        request_id: "reason-linked-request".to_owned(),
        guild_id: GUILD.to_owned(),
        actor_id: OTHER.to_owned(),
        action: "moderation.lockdown".to_owned(),
        channel_id: Some(CHANNEL.to_owned()),
        reason: format!("ordinary completion mentions member {USER}"),
        outcome: "locked_down".to_owned(),
        idempotency_key: KEY.to_owned(),
        metadata_json: "{}".to_owned(),
        created_at: TIME.to_owned(),
    };
    assert!(store
        .finish(&ticket, &audit, r#"{"outcome":"locked_down"}"#, None)
        .await
        .unwrap());

    let dry = erase_member(db.pool(), GUILD, USER, ErasureMode::DryRun)
        .await
        .unwrap();
    let rows = |table: &str| dry.iter().find(|row| row.table == table).unwrap().rows;
    assert_eq!(rows("moderation_idempotency"), 1);
    assert_eq!(rows("moderation_audit"), 1);
    assert_eq!(
        erase_member(
            db.pool(),
            GUILD,
            USER,
            ErasureMode::Execute { actor: ACTOR },
        )
        .await
        .unwrap(),
        dry
    );
    let ledger_rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM moderation_idempotency WHERE guild_id = $1 AND idempotency_key = $2",
    )
    .bind(GUILD)
    .bind(KEY)
    .fetch_one(db.pool())
    .await
    .unwrap();
    let audit_rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM moderation_audit WHERE guild_id = $1 AND idempotency_key = $2",
    )
    .bind(GUILD)
    .bind(KEY)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(ledger_rows, 0);
    assert_eq!(audit_rows, 0);
    db.close().await.unwrap();
}

#[tokio::test]
async fn operator_release_reason_snowflake_is_erased_but_replay_fence_survives() {
    const CHANNEL: &str = "999999999999999991";
    const KEY: &str = "reason-member-key";
    const ORIGINAL_HASH: &str = "sensitive-original-actor-hash";
    const TIME: &str = "2026-10-04T00:00:00.000Z";
    let Some(db) = database().await else { return };
    let store = ChannelModerationStore::from_pool(db.pool().clone());
    let ChannelClaim::Claimed { ticket } = store
        .claim(GUILD, KEY, "moderation.lockdown", ORIGINAL_HASH, TIME)
        .await
        .unwrap()
    else {
        panic!("expected a new claim");
    };
    assert!(store.claim_channel(&ticket, CHANNEL).await.unwrap());
    let inspection = store
        .inspect_channel_lane(GUILD, CHANNEL, KEY)
        .await
        .unwrap()
        .unwrap();
    store
        .force_release_channel_lane(
            &inspection,
            OTHER,
            &format!("Old request settled after member {USER} was reconciled"),
        )
        .await
        .unwrap()
        .unwrap();

    let dry = erase_member(db.pool(), GUILD, USER, ErasureMode::DryRun)
        .await
        .unwrap();
    let rows = |table: &str| dry.iter().find(|row| row.table == table).unwrap().rows;
    assert_eq!(rows("moderation_audit"), 1);
    assert_eq!(rows("moderation_idempotency"), 0);
    assert_eq!(
        erase_member(
            db.pool(),
            GUILD,
            USER,
            ErasureMode::Execute { actor: ACTOR },
        )
        .await
        .unwrap(),
        dry
    );
    let audit_rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM moderation_audit WHERE guild_id = $1 AND idempotency_key = $2",
    )
    .bind(GUILD)
    .bind(KEY)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(audit_rows, 0);
    assert_eq!(
        store
            .claim(GUILD, KEY, "moderation.lockdown", ORIGINAL_HASH, TIME)
            .await
            .unwrap(),
        ChannelClaim::Mismatch,
        "reason erasure must preserve the retired-key fence"
    );
    db.close().await.unwrap();
}

#[tokio::test]
async fn member_snowflake_idempotency_key_is_erased_from_audit_but_retained_for_replay() {
    const CHANNEL: &str = "999999999999999991";
    const KEY: &str = USER;
    const ORIGINAL_HASH: &str = "sensitive-original-actor-hash";
    const TIME: &str = "2026-10-04T00:00:00.000Z";
    let Some(db) = database().await else { return };
    let store = ChannelModerationStore::from_pool(db.pool().clone());
    let ChannelClaim::Claimed { ticket } = store
        .claim(GUILD, KEY, "moderation.lockdown", ORIGINAL_HASH, TIME)
        .await
        .unwrap()
    else {
        panic!("expected a new claim");
    };
    assert!(store.claim_channel(&ticket, CHANNEL).await.unwrap());
    let inspection = store
        .inspect_channel_lane(GUILD, CHANNEL, KEY)
        .await
        .unwrap()
        .unwrap();
    store
        .force_release_channel_lane(&inspection, OTHER, "REST settled; channel reconciled")
        .await
        .unwrap()
        .unwrap();

    let dry = erase_member(db.pool(), GUILD, USER, ErasureMode::DryRun)
        .await
        .unwrap();
    let rows = |table: &str| dry.iter().find(|row| row.table == table).unwrap().rows;
    assert_eq!(rows("moderation_audit"), 1);
    assert_eq!(rows("moderation_idempotency"), 0);
    assert_eq!(
        erase_member(
            db.pool(),
            GUILD,
            USER,
            ErasureMode::Execute { actor: ACTOR },
        )
        .await
        .unwrap(),
        dry
    );
    let audit_rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM moderation_audit WHERE guild_id = $1 AND idempotency_key = $2",
    )
    .bind(GUILD)
    .bind(KEY)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(audit_rows, 0);
    assert_eq!(
        store
            .claim(GUILD, KEY, "moderation.lockdown", ORIGINAL_HASH, TIME)
            .await
            .unwrap(),
        ChannelClaim::Mismatch,
        "erasure must retain the member-key fence"
    );
    db.close().await.unwrap();
}

/// Giveaway ids repeat across guilds, so the child predicates must scope on
/// the child row's own guild: erasing USER in GUILD deletes the colliding
/// A rows, the creator-owned rows, and the reroll round naming USER only in
/// `reroll_kind`, while the same giveaway id in the other guild and
/// unrelated members' rows survive. (Composite foreign keys bind every
/// child row to a live `giveaways` parent, so parentless orphans are
/// impossible; the `user_id` predicate branch still matches each entrant
/// row directly.)
#[tokio::test]
async fn giveaway_erasure_is_guild_scoped_and_covers_reroll_kind() {
    const OTHER_GUILD: &str = "1545644954272137298";
    let Some(db) = database().await else { return };
    sqlx::raw_sql(include_str!(
        "fixtures/member_erasure_giveaway_collision.sql"
    ))
    .execute(db.pool())
    .await
    .unwrap();
    let dry = erase_member(db.pool(), GUILD, USER, ErasureMode::DryRun)
        .await
        .unwrap();
    let rows = |table: &str| dry.iter().find(|row| row.table == table).unwrap().rows;
    assert_eq!(rows("giveaway_entries"), 2);
    assert_eq!(rows("giveaway_draws"), 3);
    assert_eq!(rows("giveaways"), 1);
    assert!(
        dry.iter()
            .filter(|row| !row.table.starts_with("giveaway"))
            .all(|row| row.rows == 0),
        "only giveaway tables seed rows"
    );
    assert_eq!(
        erase_member(
            db.pool(),
            GUILD,
            USER,
            ErasureMode::Execute { actor: ACTOR },
        )
        .await
        .unwrap(),
        dry
    );
    let entries: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT guild_id, giveaway_id, user_id FROM giveaway_entries
         ORDER BY guild_id, giveaway_id, user_id",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert_eq!(
        entries,
        vec![
            (GUILD.to_owned(), "gw-v".to_owned(), OTHER.to_owned()),
            (
                OTHER_GUILD.to_owned(),
                "gw-collide".to_owned(),
                USER.to_owned()
            ),
        ]
    );
    let draws: Vec<(String, String, i32)> = sqlx::query_as(
        "SELECT guild_id, giveaway_id, draw_no FROM giveaway_draws
         ORDER BY guild_id, giveaway_id, draw_no",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert_eq!(
        draws,
        vec![
            (GUILD.to_owned(), "gw-v".to_owned(), 0),
            (OTHER_GUILD.to_owned(), "gw-collide".to_owned(), 0),
        ]
    );
    let definitions: Vec<(String, String)> =
        sqlx::query_as("SELECT guild_id, id FROM giveaways ORDER BY guild_id, id")
            .fetch_all(db.pool())
            .await
            .unwrap();
    assert_eq!(
        definitions,
        vec![
            (GUILD.to_owned(), "gw-collide".to_owned()),
            (GUILD.to_owned(), "gw-reroll".to_owned()),
            (GUILD.to_owned(), "gw-v".to_owned()),
            (OTHER_GUILD.to_owned(), "gw-collide".to_owned()),
        ]
    );
    assert!(
        erase_member(db.pool(), GUILD, USER, ErasureMode::DryRun)
            .await
            .unwrap()
            .iter()
            .all(|row| row.rows == 0),
        "a second run reports zero"
    );
    assert_eq!(audit_count(db.pool()).await, 1);
    db.close().await.unwrap();
}

#[tokio::test]
async fn privacy_delete_erases_voice_seeding_in_the_requested_guild() {
    use two_bot_cutover::retention::{request_user_deletion, run_retention, RetentionMode};

    let Some(db) = database().await else { return };
    let pool = db.pool();
    sqlx::raw_sql(include_str!("fixtures/voice_seeding_erasure.sql"))
        .execute(pool)
        .await
        .unwrap();
    let tables = [
        "voice_seeding_daily",
        "voice_spark_events",
        "member_voice_seeding_stats",
        "member_badges",
        "lobby_beacons",
        "member_beacon_opt_outs",
        "member_leaderboard_opt_outs",
    ];
    request_user_deletion(pool, GUILD, USER).await.unwrap();
    let erasure = run_retention(pool, RetentionMode::Execute).await.unwrap();
    assert_eq!(erasure.deletions_completed, 1);
    for table in tables {
        let rows = snapshot(pool, table).await;
        let (subject, other): (Vec<_>, Vec<_>) = rows.iter().partition(|row| row.contains(USER));
        assert_eq!((subject.len(), other.len()), (1, 1), "{table}");
        assert!(subject[0].contains("1545644954272137298"), "{table}");
        assert!(
            other[0].contains(GUILD) && other[0].contains(OTHER),
            "{table}"
        );
    }
    db.close().await.unwrap();
}

#[tokio::test]
async fn voice_seeding_expiry_matches_dry_run_and_keeps_member_aggregates() {
    use two_bot_cutover::retention::{handle_guild_delete, run_retention, RetentionMode};

    let Some(db) = database().await else { return };
    let pool = db.pool();
    sqlx::raw_sql(include_str!("fixtures/voice_seeding_erasure.sql"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("UPDATE voice_spark_events SET occurred_at = now() - interval '91 days' WHERE idempotency_key = 'foreign'")
        .execute(pool).await.unwrap();
    assert!(handle_guild_delete(pool, "1545644954272137298", None)
        .await
        .unwrap());
    let dry = run_retention(pool, RetentionMode::DryRun).await.unwrap();
    assert_eq!(
        (dry.voice_seeding_detail_expired, dry.guild_rows_purged),
        (3, 6)
    );
    assert_eq!(snapshot(pool, "voice_spark_events").await.len(), 6);
    let live = run_retention(pool, RetentionMode::Execute).await.unwrap();
    assert_eq!((dry.total_deleted(), live.total_deleted()), (9, 9));
    assert_eq!(
        (live.voice_seeding_detail_expired, live.guild_rows_purged),
        (3, 6)
    );
    for (table, expected) in [
        ("voice_spark_events", 4),
        ("lobby_beacons", 2),
        ("voice_seeding_daily", 2),
        ("member_voice_seeding_stats", 2),
        ("member_badges", 2),
    ] {
        assert_eq!(snapshot(pool, table).await.len(), expected, "{table}");
    }
    assert!(snapshot(pool, "lobby_beacons")
        .await
        .iter()
        .any(|row| row.contains("\"status\": \"open\"")));
    db.close().await.unwrap();
}
