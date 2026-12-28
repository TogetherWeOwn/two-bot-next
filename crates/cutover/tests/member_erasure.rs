//! Full-schema erasure acceptance, only on the guarded disposable test service.

use sqlx::PgPool;
use two_bot_core::gateway_funnel::FunnelBatch;
use two_bot_core::gateway_session::GatewaySession;
use two_bot_core::member_moderation::{AuditRow, MemberModerationStore};
use two_bot_core::member_moderation_store::{PgMemberModerationStore, WarningHistoryEntry};
use two_bot_core::{ChannelAuditRow, ChannelClaim, ChannelModerationStore, EventType, FunnelEvent};
use two_bot_cutover::gateway_session::{FunnelDispatch, GatewayJob, GatewaySessionStore};
use two_bot_cutover::member_erasure::{
    erase_member, kept_for_unban, plan, schema_gaps, ErasureMode,
};
use two_bot_cutover::retention::{
    cancel_guild_purge, handle_guild_delete, request_user_deletion, run_retention,
    run_retention_with_cutover, RetentionMode, RetentionReport, V12Cutover,
};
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

/// Queue rows by sequence: 1 to 4 are goodbyes that do not say who left, 5 to 8
/// belong to somebody else or to nobody, 9 is a nameless goodbye elsewhere.
async fn seed_goodbyes(pool: &PgPool) {
    let goodbye = |more: &str| {
        format!(r#"{{"Goodbye":{{"guild_id":1,"username":"fixture","bot":false{more}}}}}"#)
    };
    let marked = goodbye("").replacen('{', r#"{"interrupted_interaction":"send","#, 1);
    let quoted = goodbye("").replace("fixture", r#"\"member_id\":5"#);
    let named = goodbye(&format!(r#","member_id":{OTHER}"#));
    let welcome = format!(r#"{{"Welcome":{{"guild_id":1,"member_id":{OTHER}}}}}"#);
    let interaction = r#"{"interrupted_interaction":"5"}"#.to_owned();
    let rows = [
        (GUILD, "pending", 0, Some(goodbye(""))),
        (GUILD, "failed", 3, Some(goodbye(r#","member_id":null"#))),
        (GUILD, "running", 1, Some(marked)),
        (GUILD, "pending", 2, Some(quoted)),
        (GUILD, "pending", 0, Some(named)),
        (GUILD, "pending", 1, Some(welcome)),
        (GUILD, "running", 1, Some(interaction)),
        (GUILD, "completed", 1, None),
        ("1", "pending", 0, Some(goodbye(""))),
    ];
    for (seq, (guild, state, attempts, payload)) in (1_i64..).zip(rows) {
        sqlx::query(
            "INSERT INTO gateway_onboarding_jobs
               (guild_id, shard_id, session_id, seq, occurred_at_ms, payload, state, attempts)
             VALUES ($1, 0, 'fixture', $2, 0, $3, $4, $5)",
        )
        .bind(guild)
        .bind(seq)
        .bind(payload)
        .bind(state)
        .bind(attempts)
        .execute(pool)
        .await
        .unwrap();
    }
}

async fn queue_rows(pool: &PgPool) -> Vec<i64> {
    sqlx::query_scalar("SELECT seq FROM gateway_onboarding_jobs ORDER BY seq")
        .fetch_all(pool)
        .await
        .unwrap()
}

/// Until 21 October 2026 a queued goodbye did not say who left. Nobody can rule
/// out that it names the erased member, so an erasure takes all of its server.
#[tokio::test]
async fn erasure_takes_the_goodbyes_that_do_not_say_who_left() {
    let Some(db) = database().await else { return };
    seed_goodbyes(db.pool()).await;
    let queue = |counts: Vec<two_bot_cutover::member_erasure::TableCount>| {
        let row = counts
            .into_iter()
            .find(|row| row.table == "gateway_onboarding_jobs");
        row.unwrap().rows
    };
    let dry = erase_member(db.pool(), GUILD, USER, ErasureMode::DryRun).await;
    assert_eq!(queue(dry.unwrap()), 4);
    let execute = || {
        erase_member(
            db.pool(),
            GUILD,
            USER,
            ErasureMode::Execute { actor: ACTOR },
        )
    };

    let deny = "ALTER TABLE member_erasure_audit ADD CONSTRAINT deny CHECK (false) NOT VALID";
    sqlx::query(deny).execute(db.pool()).await.unwrap();
    assert!(execute().await.is_err());
    assert_eq!(queue_rows(db.pool()).await, Vec::from_iter(1..=9));
    let allow = "ALTER TABLE member_erasure_audit DROP CONSTRAINT deny";
    sqlx::query(allow).execute(db.pool()).await.unwrap();

    assert_eq!(queue(execute().await.unwrap()), 4);
    assert_eq!(queue_rows(db.pool()).await, [5, 6, 7, 8, 9]);
    assert_eq!(queue(execute().await.unwrap()), 0);
    db.close().await.unwrap();
}

/// The same for a `/privacy delete` request that is almost 72 hours old. No
/// gateway runs, and the queue is stuck behind a failed job.
#[tokio::test]
async fn requested_deletion_takes_them_within_72_hours() {
    let Some(db) = database().await else { return };
    seed_goodbyes(db.pool()).await;
    request_user_deletion(db.pool(), GUILD, USER).await.unwrap();
    sqlx::query(
        "UPDATE retention_deletion_requests SET requested_at = now() - interval '71 hours 50 minutes'",
    )
    .execute(db.pool())
    .await
    .unwrap();
    let dry = run_retention(db.pool(), RetentionMode::DryRun)
        .await
        .unwrap();
    assert_eq!((dry.deletions_completed, dry.deletions_overdue), (1, 0));
    assert_eq!(queue_rows(db.pool()).await, Vec::from_iter(1..=9));

    let run = run_retention(db.pool(), RetentionMode::Execute)
        .await
        .unwrap();
    assert_eq!((run.deletions_completed, run.deletions_overdue), (1, 0));
    assert_eq!(queue_rows(db.pool()).await, [5, 6, 7, 8, 9]);
    let in_time: bool = sqlx::query_scalar(
        "SELECT completed_at - requested_at < interval '72 hours' FROM retention_deletion_requests",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert!(in_time);
    db.close().await.unwrap();
}

/// Each saved session, and whether nothing vouches for it.
async fn saved_sessions(pool: &PgPool) -> Vec<(String, i32, bool)> {
    sqlx::query_as(
        "SELECT guild_id, shard_id, verified_checkpoint IS NULL FROM gateway_sessions ORDER BY 1, 2",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

fn session(id: &str, sequence: u64) -> GatewaySession {
    GatewaySession {
        session_id: id.into(),
        sequence,
        resume_url: "wss://gateway-us-east1-b.discord.gg".into(),
        updated_at_ms: 1_790_000_000_000,
    }
}

/// Discord sends a resumed session what the bot missed, also what happened
/// before the erasure. The next start has to know that.
#[tokio::test]
async fn erasure_limits_the_replay_of_its_server() {
    let Some(db) = database().await else { return };
    for (guild, shard) in [(GUILD, 0), (GUILD, 1), ("1", 0)] {
        GatewaySessionStore::new(db.pool().clone(), guild.into(), shard)
            .commit_dispatch(&session("fixture", 5), FunnelBatch::default())
            .await
            .unwrap();
    }
    let all = |limited| {
        [("1", 0, false), (GUILD, 0, limited), (GUILD, 1, limited)]
            .map(|(guild, shard, limited)| (guild.to_owned(), shard, limited))
    };
    let erase = |mode| erase_member(db.pool(), GUILD, USER, mode);
    let execute = ErasureMode::Execute { actor: ACTOR };

    erase(ErasureMode::DryRun).await.unwrap();
    assert_eq!(saved_sessions(db.pool()).await, all(false), "a dry run");
    let deny = "ALTER TABLE member_erasure_audit ADD CONSTRAINT deny CHECK (false) NOT VALID";
    sqlx::query(deny).execute(db.pool()).await.unwrap();
    assert!(erase(execute).await.is_err());
    assert_eq!(saved_sessions(db.pool()).await, all(false), "a failed one");
    let allow = "ALTER TABLE member_erasure_audit DROP CONSTRAINT deny";
    sqlx::query(allow).execute(db.pool()).await.unwrap();

    erase(execute).await.unwrap();
    assert_eq!(saved_sessions(db.pool()).await, all(true), "the erasure");
    // PostgreSQL keeps in each row which transaction wrote it.
    let servers_of_receipts: Vec<String> = sqlx::query_scalar(
        "SELECT guild_id FROM gateway_sessions JOIN member_erasure_audit
         ON gateway_sessions.xmin = member_erasure_audit.xmin",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert!(servers_of_receipts.is_empty(), "{servers_of_receipts:?}");
    db.close().await.unwrap();
}

/// A bot that ran through the erasure may hold events from before it. It must not
/// save them, also if it has begun another session since.
#[tokio::test]
async fn running_bot_saves_nothing_after_an_erasure() {
    let Some(db) = database().await else { return };
    let new_store = || GatewaySessionStore::new(db.pool().clone(), GUILD.into(), 0);
    let join = || FunnelBatch {
        events: vec![FunnelEvent {
            guild_id: GUILD.parse().unwrap(),
            member_id: Some(USER.parse().unwrap()),
            event_type: EventType::MemberJoin,
            occurred_at: "2026-09-21T10:00:00.000Z".into(),
            source: "gateway".into(),
            metadata: None,
            dedupe_token: None,
        }],
        ..Default::default()
    };
    let save = async |store: &GatewaySessionStore, session: GatewaySession, with_job: bool| {
        if with_job {
            let job = GatewayJob {
                payload: format!(r#"{{"Welcome":{{"guild_id":{GUILD},"member_id":{USER}}}}}"#),
                occurred_at_ms: session.updated_at_ms,
            };
            let saved = store.commit_dispatch_with_job(&session, join(), Some(job));
            saved.await.map(|_| ())
        } else {
            let batch = join();
            let saved = store.commit_funnel_group(vec![FunnelDispatch { session, batch }]);
            saved.await.map(|_| ())
        }
    };
    let about_member = async || -> i64 {
        sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM events WHERE member_id = $1)
                  + (SELECT count(*) FROM members WHERE member_id = $1)
                  + (SELECT count(*) FROM gateway_onboarding_jobs WHERE payload IS NOT NULL)",
        )
        .bind(USER)
        .fetch_one(db.pool())
        .await
        .unwrap()
    };

    for (resumed, with_job) in [(false, false), (false, true), (true, false), (true, true)] {
        let case = format!("resumed {resumed}, with a job {with_job}");
        let mut store = new_store();
        save(&store, session("before", 5), with_job).await.unwrap();
        if resumed {
            store = new_store();
            assert!(store.load_for_boot().await.unwrap().0.is_some(), "{case}");
        }
        let execute = ErasureMode::Execute { actor: ACTOR };
        erase_member(db.pool(), GUILD, USER, execute).await.unwrap();

        for sequence in [6, 7] {
            let refused = save(&store, session("before", sequence), with_job).await;
            let reason = refused.expect_err(&case).to_string();
            assert!(
                reason.contains("record changed from outside"),
                "{case}: {reason}"
            );
        }
        assert_eq!(about_member().await, 0, "{case}");

        // One start still catches up when the next erasure and the next start come.
        let earlier = new_store();
        earlier.load_for_boot().await.unwrap();
        erase_member(db.pool(), GUILD, USER, execute).await.unwrap();

        let store = new_store();
        assert!(store.limits_replay_to().await.unwrap().is_none(), "{case}");
        let saved = store.load_for_boot().await.unwrap().0.unwrap();
        assert_eq!((saved.session_id.as_str(), saved.sequence), ("before", 5));
        assert!(store.limits_replay_to().await.unwrap().is_some(), "{case}");
        let refused = save(&earlier, session("before", 6), with_job).await;
        let reason = refused.expect_err(&case).to_string();
        assert!(
            reason.contains("record changed from outside"),
            "{case}, the earlier start: {reason}"
        );
        assert_eq!(about_member().await, 0, "{case}, the earlier start");
        save(&store, session("before", 6), with_job).await.unwrap();
        assert!(store.limits_replay_to().await.unwrap().is_some(), "{case}");
        save(&store, session("after", 1), with_job).await.unwrap();
        assert!(store.limits_replay_to().await.unwrap().is_none(), "{case}");
        store.clear().await.unwrap();
        save(&store, session("own", 1), with_job).await.unwrap();
        store.clear().await.unwrap();
        erase_member(db.pool(), GUILD, USER, execute).await.unwrap();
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

const BANNED: &str = "2026-12-25T00:00:00Z";
const A_YEAR_LATER: &str = "2027-12-25T00:00:00Z";
const DUE: &str = "2027-12-25T00:00:01Z";
const AFTER_THE_DELETION: &str = "2099-01-01T00:00:00Z";

/// USER, banned for a year the way `/tempban` does it.
async fn temporary_ban(pool: &PgPool) -> PgMemberModerationStore {
    let store = PgMemberModerationStore::new(pool.clone(), GUILD);
    let reason = "Temporary ban expired: staff text";
    let attempt = store
        .stage_unban(GUILD, USER, A_YEAR_LATER, reason, "tempban", BANNED)
        .await
        .unwrap();
    store
        .confirm_ban_attempt(GUILD, USER, "tempban", attempt, BANNED)
        .await
        .unwrap();
    store
        .activate_staged_unban(GUILD, USER, "tempban", BANNED)
        .await
        .unwrap();
    store
}

/// `/privacy delete` and the next retention run: how many it completed and held.
async fn delete_on_request(pool: &PgPool) -> (u64, u64) {
    request_user_deletion(pool, GUILD, USER).await.unwrap();
    let report = run_retention(pool, RetentionMode::Execute).await.unwrap();
    (report.deletions_completed, report.deletions_deferred)
}

/// What the ban tables say about USER.
async fn ban_rows(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT concat_ws(' ', 'unban', request_id, state, reason)
           FROM moderation_scheduled_unbans WHERE user_id = $1 AND guild_id = $2
         UNION ALL SELECT concat_ws(' ', 'ban', request_id, state)
           FROM moderation_member_bans WHERE user_id = $1 AND guild_id = $2
         ORDER BY 1",
    )
    .bind(USER)
    .bind(GUILD)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// Only the saved unban lifts the ban, so it stays, and nothing else does.
#[tokio::test]
async fn a_year_long_temporary_ban_delays_no_deletion_and_still_ends() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    seed(pool).await;
    sqlx::query("DELETE FROM retention_deletion_requests")
        .execute(pool)
        .await
        .unwrap();
    let store = temporary_ban(pool).await;
    let others = |rows: Vec<String>| -> Vec<String> {
        let own = |row: &String| row.contains(USER) && row.contains(GUILD);
        rows.into_iter().filter(|row| !own(row)).collect()
    };
    let tables = ["moderation_scheduled_unbans", "moderation_member_bans"];
    let mut history = Vec::new();
    for table in tables {
        history.push(others(snapshot(pool, table).await));
        assert_eq!(history.last().unwrap().len(), 3);
    }

    // The second request comes from somebody who asks again during the ban.
    for _ in 0..2 {
        assert_eq!(delete_on_request(pool).await, (1, 0));
        assert_eq!(
            ban_rows(pool).await,
            [
                "ban tempban accepted",
                "unban tempban pending The temporary ban has ended"
            ]
        );
        for row in erase_member(pool, GUILD, USER, ErasureMode::DryRun)
            .await
            .unwrap()
        {
            assert!(
                row.rows == 0 || row.table == "retention_deletion_requests",
                "{} still has data",
                row.table
            );
        }
    }

    let due = store.claim_due_unbans(GUILD, DUE, 25).await.unwrap();
    assert_eq!(due.len(), 1, "the ban must still end");
    assert_eq!((&*due[0].user_id, &*due[0].request_id), (USER, "tempban"));
    let recorded = AuditRow {
        request_id: "tempban:unban".to_owned(),
        guild_id: GUILD.to_owned(),
        actor_id: "123456789012345681".to_owned(),
        action: "moderation.unban_scheduled",
        target_id: Some(USER.to_owned()),
        reason: due[0].reason.clone(),
        outcome: "unbanned",
        idempotency_key: "tempban".to_owned(),
        metadata_json: "{}".to_owned(),
    };
    store.record_audit(&recorded).await.unwrap();
    store
        .complete_unban("tempban", &due[0].claim_token)
        .await
        .unwrap();

    // The bot can stop here. Whichever run comes next finds the settled unban.
    assert_eq!(ban_rows(pool).await.len(), 2);
    run_retention(pool, RetentionMode::Execute).await.unwrap();
    assert_eq!(ban_rows(pool).await, [""; 0]);
    let audit = others(snapshot(pool, "moderation_audit").await);
    assert_eq!(snapshot(pool, "moderation_audit").await, audit);
    for (table, before) in tables.into_iter().zip(history) {
        assert_eq!(snapshot(pool, table).await, before, "{table}");
    }
    db.close().await.unwrap();
}

#[tokio::test]
async fn a_later_ban_releases_what_the_deletion_kept() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let store = temporary_ban(pool).await;
    assert_eq!(delete_on_request(pool).await, (1, 0));
    assert_eq!(ban_rows(pool).await.len(), 2);

    let attempt = store
        .stage_ban(GUILD, USER, "permanent", AFTER_THE_DELETION)
        .await
        .unwrap();
    store
        .confirm_ban_attempt(GUILD, USER, "permanent", attempt, AFTER_THE_DELETION)
        .await
        .unwrap();
    run_retention(pool, RetentionMode::Execute).await.unwrap();
    assert_eq!(ban_rows(pool).await, ["ban permanent accepted"]);
    let due = store.claim_due_unbans(GUILD, DUE, 25).await.unwrap();
    assert!(due.is_empty(), "nothing may lift the later ban");
    db.close().await.unwrap();
}

/// Without its row, nothing would stop the kept unban from lifting the new ban.
#[tokio::test]
async fn a_ban_that_is_being_sent_holds_the_deletion_until_its_answer() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let store = temporary_ban(pool).await;
    let attempt = store
        .stage_ban(GUILD, USER, "permanent", BANNED)
        .await
        .unwrap();
    assert_eq!(delete_on_request(pool).await, (0, 1));
    let operator = ErasureMode::Execute { actor: ACTOR };
    assert!(erase_member(pool, GUILD, USER, operator).await.is_err());

    store
        .confirm_ban_attempt(GUILD, USER, "permanent", attempt, BANNED)
        .await
        .unwrap();
    let report = run_retention(pool, RetentionMode::Execute).await.unwrap();
    assert_eq!(report.deletions_completed, 1);
    assert_eq!(ban_rows(pool).await, [""; 0]);
    db.close().await.unwrap();
}

/// `erase-member` counts what it deletes. An unban that is being sent keeps its claim,
/// so the bot can still finish it.
#[tokio::test]
async fn the_operators_erasure_keeps_a_running_unban_and_counts_the_truth() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let store = temporary_ban(pool).await;
    sqlx::query(
        "INSERT INTO moderation_warnings (id, guild_id, user_id, actor_id, reason, request_id, created_at)
         VALUES ('w', $1, $2, $3, 'staff text', 'w', now())",
    )
    .bind(GUILD)
    .bind(USER)
    .bind(OTHER)
    .execute(pool)
    .await
    .unwrap();
    let due = store.claim_due_unbans(GUILD, DUE, 25).await.unwrap();
    let dry = erase_member(pool, GUILD, USER, ErasureMode::DryRun)
        .await
        .unwrap();
    let deleted: Vec<_> = dry.iter().filter(|row| row.rows > 0).collect();
    assert_eq!(deleted.len(), 1);
    assert_eq!(
        (&*deleted[0].table, deleted[0].rows),
        ("moderation_warnings", 1)
    );
    assert_eq!(kept_for_unban(pool, GUILD, USER).await.unwrap(), 2);

    let operator = ErasureMode::Execute { actor: ACTOR };
    assert_eq!(
        erase_member(pool, GUILD, USER, operator).await.unwrap(),
        dry
    );
    assert_eq!(audit_count(pool).await, 1);
    assert_eq!(kept_for_unban(pool, GUILD, USER).await.unwrap(), 2);
    assert_eq!(
        ban_rows(pool).await,
        [
            "ban tempban accepted",
            "unban tempban running The temporary ban has ended"
        ]
    );

    store
        .complete_unban("tempban", &due[0].claim_token)
        .await
        .unwrap();
    run_retention(pool, RetentionMode::Execute).await.unwrap();
    assert_eq!(ban_rows(pool).await, [""; 0]);
    db.close().await.unwrap();
}

/// `/privacy delete` and a retention run in a server that the bot was removed from.
async fn delete_after_removal(
    pool: &PgPool,
    confirmed: &'static [&'static str],
) -> RetentionReport {
    request_user_deletion(pool, GUILD, USER).await.unwrap();
    handle_guild_delete(pool, GUILD, Some(false)).await.unwrap();
    let cutover = V12Cutover::from_env();
    run_retention_with_cutover(pool, RetentionMode::Execute, cutover, move |_| {
        confirmed.iter().map(|guild| (*guild).to_owned()).collect()
    })
    .await
    .unwrap()
}

/// Discord can report a removal that is not true, and the bot can come back before the
/// purge ran. Until then the ban must be able to end.
#[tokio::test]
async fn a_server_purge_that_waits_leaves_the_kept_ban_for_a_return() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let store = temporary_ban(pool).await;
    let kept = [
        "ban tempban accepted",
        "unban tempban pending The temporary ban has ended",
    ];

    let unconfirmed = delete_after_removal(pool, &[]).await;
    assert_eq!(unconfirmed.deletions_completed, 1);
    assert_eq!(unconfirmed.guild_purges_unconfirmed, 1);
    assert_eq!(ban_rows(pool).await, kept);

    sqlx::query(
        "INSERT INTO moderation_idempotency
           (guild_id, idempotency_key, action, request_hash, state, claimed_at)
         VALUES ($1, 'other member', 'kick', 'hash', 'in_flight', now())",
    )
    .bind(GUILD)
    .execute(pool)
    .await
    .unwrap();
    let deferred = delete_after_removal(pool, &[GUILD]).await;
    assert_eq!(deferred.deletions_completed, 1);
    assert_eq!(deferred.guild_purges_deferred, 1);
    assert_eq!(ban_rows(pool).await, kept);

    assert!(cancel_guild_purge(pool, GUILD, None).await.unwrap());
    let due = store.claim_due_unbans(GUILD, DUE, 25).await.unwrap();
    assert_eq!(due.len(), 1, "the ban must still end");
    db.close().await.unwrap();
}

/// A deletion never waits in a server that the bot left, because the purge would wait
/// for the deletion. The purge then takes everything. If the bot returns first, a ban
/// without its answer goes with the rest once staff settled it.
#[tokio::test]
async fn a_ban_without_its_answer_delays_nothing_in_a_server_the_bot_left() {
    for returns in [false, true] {
        let Some(db) = database().await else { return };
        let pool = db.pool();
        let store = temporary_ban(pool).await;
        let attempt = store
            .stage_ban(GUILD, USER, "permanent", "2026-12-25T00:00:01Z")
            .await
            .unwrap();
        let confirmed: &[&str] = if returns { &[] } else { &[GUILD] };
        let report = delete_after_removal(pool, confirmed).await;
        assert_eq!(report.deletions_completed, 1);
        if returns {
            assert_eq!(ban_rows(pool).await.len(), 3);
            cancel_guild_purge(pool, GUILD, None).await.unwrap();
            let due = store.claim_due_unbans(GUILD, DUE, 25).await.unwrap();
            assert!(due.is_empty(), "nothing may lift the ban that was sent");
            store
                .confirm_ban_attempt(GUILD, USER, "permanent", attempt, BANNED)
                .await
                .unwrap();
            run_retention(pool, RetentionMode::Execute).await.unwrap();
        } else {
            assert_eq!(report.guild_purges_unconfirmed, 0);
        }
        assert_eq!(ban_rows(pool).await, [""; 0]);
        db.close().await.unwrap();
    }
}

/// A restore leaves an unban that the bot never sends. Its rows stay through further
/// deletions while the ban lasts, and no longer. A later ban replaces it, also if an
/// import brought it without its ban.
#[tokio::test]
async fn a_quarantined_unban_is_kept_until_the_ban_was_to_end_or_is_replaced() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let store = temporary_ban(pool).await;
    let quarantine = |ends: &'static str, uncertain: bool| {
        sqlx::query(
            "UPDATE moderation_scheduled_unbans SET state = 'quarantined', claim_token = NULL,
               execute_at = now() + $1::text::interval, dispatch_uncertain = $2",
        )
        .bind(ends)
        .bind(uncertain)
        .execute(pool)
    };
    quarantine("300 days", false).await.unwrap();
    for _ in 0..2 {
        assert_eq!(delete_on_request(pool).await, (1, 0));
        let operator = ErasureMode::Execute { actor: ACTOR };
        erase_member(pool, GUILD, USER, operator).await.unwrap();
        assert_eq!(
            ban_rows(pool).await,
            [
                "ban tempban accepted",
                "unban tempban quarantined The temporary ban has ended"
            ]
        );
    }
    // The bot stopped while it sent this one, so it cannot be claimed or replaced.
    quarantine("-1 second", true).await.unwrap();
    run_retention(pool, RetentionMode::Execute).await.unwrap();
    assert_eq!(ban_rows(pool).await, [""; 0]);

    for imported in [false, true] {
        let store = temporary_ban(pool).await;
        quarantine("300 days", false).await.unwrap();
        if imported {
            sqlx::query("DELETE FROM moderation_member_bans WHERE request_id = 'tempban'")
                .execute(pool)
                .await
                .unwrap();
        }
        assert_eq!(delete_on_request(pool).await, (1, 0));
        let later = ["first", "second"][usize::from(imported)];
        let attempt = store
            .stage_ban(GUILD, USER, later, AFTER_THE_DELETION)
            .await
            .unwrap();
        store
            .confirm_ban_attempt(GUILD, USER, later, attempt, AFTER_THE_DELETION)
            .await
            .unwrap();
        run_retention(pool, RetentionMode::Execute).await.unwrap();
        assert_eq!(ban_rows(pool).await, [format!("ban {later} accepted")]);
    }

    // Without a deletion, the record of a restored temporary ban stays for staff.
    let reason = "Temporary ban expired: staff text";
    let attempt = store
        .stage_unban(GUILD, OTHER, A_YEAR_LATER, reason, "restored", BANNED)
        .await
        .unwrap();
    store
        .confirm_ban_attempt(GUILD, OTHER, "restored", attempt, BANNED)
        .await
        .unwrap();
    quarantine("300 days", false).await.unwrap();
    let attempt = store
        .stage_ban(GUILD, OTHER, "third", BANNED)
        .await
        .unwrap();
    store
        .confirm_ban_attempt(GUILD, OTHER, "third", attempt, BANNED)
        .await
        .unwrap();
    run_retention(pool, RetentionMode::Execute).await.unwrap();
    let state: String = sqlx::query_scalar(
        "SELECT state FROM moderation_scheduled_unbans WHERE request_id = 'restored'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(state, "quarantined");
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

/// Giveaway ids repeat across guilds, so the child predicates must scope on
/// the child row's own guild: erasing USER in GUILD deletes the colliding
/// A entry and the creator-owned rows. Draws of other people's giveaways stay
/// without USER, also the reroll round naming USER only in `reroll_kind`, while
/// the same giveaway id in the other guild and unrelated members' rows survive. (Composite foreign keys bind every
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
    assert_eq!(rows("giveaway_draws"), 1);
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
    let draws: Vec<String> = sqlx::query_scalar(
        "SELECT concat_ws(' ', guild_id, giveaway_id, draw_no, winner_ids, reroll_kind)
           FROM giveaway_draws ORDER BY guild_id, giveaway_id, draw_no",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert_eq!(
        draws,
        [
            format!(
                r#"{GUILD} gw-collide 0 ["{}", "{OTHER}"]"#,
                "0".repeat(USER.len())
            ),
            format!(r#"{GUILD} gw-reroll 1 ["{OTHER}"] single:0"#),
            format!(r#"{GUILD} gw-v 0 ["{OTHER}"]"#),
            format!(r#"{OTHER_GUILD} gw-collide 0 ["{USER}"]"#),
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

/// A running draw has read the entries already. It may not save USER as a winner
/// later, so it loses its claim. Draws that USER did not enter go on.
#[tokio::test]
async fn erasure_restarts_only_the_running_draws_that_the_member_entered() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    sqlx::raw_sql(include_str!(
        "fixtures/member_erasure_giveaway_collision.sql"
    ))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("UPDATE giveaways SET claim_token = 'running', claimed_at = ends_at")
        .execute(pool)
        .await
        .unwrap();
    erase_member(pool, GUILD, USER, ErasureMode::Execute { actor: ACTOR })
        .await
        .unwrap();
    let running: Vec<String> = sqlx::query_scalar(
        "SELECT concat_ws(' ', guild_id, id) FROM giveaways
          WHERE claim_token IS NOT NULL AND claimed_at IS NOT NULL ORDER BY 1",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        running,
        [
            format!("{GUILD} gw-reroll"),
            format!("{GUILD} gw-v"),
            "1545644954272137298 gw-collide".to_owned(),
        ]
    );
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
