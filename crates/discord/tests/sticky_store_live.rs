#![cfg(feature = "db")]
//! Live sticky store verification (TOG-10082) — agent-testdb only.
//!
//! Needs a reachable Postgres. Run with:
//! `cargo test -p two-bot-discord --features db --test sticky_store_live`
//!
//! The default URL targets the documented agent-testdb credential
//! (`agent_test`, empty password); override with
//! `STICKY_TEST_DATABASE_URL`. Parsed options must target `agent-testdb:5432`,
//! user/database `agent_test`, empty password, no Unix socket. Loopback and
//! lookalike hosts are not approved test containers. Each live test creates
//! its own scratch schema and drops it at the end.
//!
//! Applies the real `0150_sticky_messages.sql` migration plus the
//! `0454_sticky_delivery_uncertainty.sql` fence column and the
//! `0517_sticky_old_messages.sql` table (single-statement
//! `raw_sql`, so the checked-in files are what gets verified), then drives
//! the card acceptance end to end: bursts coalesce to one re-post, remove
//! clears state, updates preserve the live post columns, and an uncertain
//! delivery fences the channel past lease expiry until a definitive
//! outcome or an administrator reconfigure.

use std::time::{SystemTime, UNIX_EPOCH};

use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{ConnectOptions, PgPool};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use two_bot_core::sticky::store::{
    audit_sticky, claim_sticky_post, delete_sticky, get_sticky, mark_sticky_delivery_uncertain,
    put_sticky, record_sticky_post, settle_sticky_post, start_sticky_post,
};
use two_bot_core::sticky::{
    decide_activity, ActivityDecision, PutSticky, RemoveOutcome, StickyAudit, StickyAuditAction,
    StickyAuditOutcome, UnconfirmedPost,
};
use two_bot_discord::repost::{finish_sticky_cleanup, release_sticky_post, GoneSticky, NotPosted};
use two_bot_discord::ActionExecutor;

/// A real proof for `claim_token`: the executor refuses this channel id before sending.
async fn refused_post(claim_token: &str) -> NotPosted {
    let _ = two_bot_testsupport::rustls_provider().install_default();
    let nowhere = Some("http://127.0.0.1:9".to_owned());
    let nonce = now_ms().unsigned_abs();
    ActionExecutor::with_proxy("fixture-token".to_owned(), nowhere)
        .unwrap()
        .post_sticky("not-a-channel", "text", nonce, claim_token)
        .await
        .unwrap_err()
        .not_posted
        .unwrap()
}

/// A real proof: Discord confirms the delete of this message.
async fn gone(channel: &str, message: &str) -> GoneSticky {
    let _ = two_bot_testsupport::rustls_provider().install_default();
    let discord = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", discord.local_addr().unwrap());
    let executor = ActionExecutor::with_proxy("fixture-token".to_owned(), Some(origin)).unwrap();
    let confirm = async {
        let (mut client, _) = discord.accept().await.unwrap();
        let _ = client.read(&mut [0; 4096]).await.unwrap();
        let answer = b"HTTP/1.1 204 No Content\r\n\r\n";
        client.write_all(answer).await.unwrap();
    };
    let (deleted, ()) = tokio::join!(
        executor.delete_old_sticky(channel, message, "test"),
        confirm
    );
    deleted.unwrap()
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock before epoch")
        .as_millis() as i64
}

const TEST_URL: &str = "postgres://agent_test:@agent-testdb:5432/agent_test";
const DDL: &str = include_str!("../../cutover/migrations/0150_sticky_messages.sql");
const DDL_UNCERTAINTY: &str =
    include_str!("../../cutover/migrations/0454_sticky_delivery_uncertainty.sql");
const DDL_OLD_MESSAGES: &str =
    include_str!("../../cutover/migrations/0517_sticky_old_messages.sql");

fn test_options(url: &str) -> Result<PgConnectOptions, &'static str> {
    // sqlx applies query-string overrides (host, hostaddr, user, dbname,
    // port) while parsing. Validate the effective options, not URL substrings.
    let options = two_bot_core::database_tls::connect_options(
        url,
        two_bot_core::database_tls::TlsPolicy::LocalOnly,
    )
    .map_err(|_| "invalid test URL")?;
    if options.get_host() != "agent-testdb" || options.get_socket().is_some() {
        return Err("refusing non-test host");
    }
    if options.get_port() != 5432
        || options.get_username() != "agent_test"
        || options.get_database() != Some("agent_test")
        || options
            .to_url_lossy()
            .password()
            .is_some_and(|password| !password.is_empty())
    {
        return Err("refusing non-test database or credential");
    }
    Ok(options.password(""))
}

async fn scratch_pool() -> (PgPool, PgConnectOptions, String) {
    let url = std::env::var("STICKY_TEST_DATABASE_URL").unwrap_or_else(|_| TEST_URL.to_owned());
    let options = test_options(&url).expect("only documented agent-testdb options are allowed");
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options.clone())
        .await
        .expect("connect agent-testdb (see crate docs for the expected credential)");
    let schema = two_bot_testsupport::create_test_schema(&admin)
        .await
        .expect("create scratch schema");
    admin.close().await;
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect_with(options.clone().options([("search_path", schema.as_str())]))
        .await
        .expect("connect scratch schema");
    (pool, options, schema)
}

async fn cleanup(pool: PgPool, options: PgConnectOptions, schema: String) {
    pool.close().await;
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .expect("reconnect for cleanup");
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await
        .expect("drop scratch schema");
    admin.close().await;
}

#[tokio::test]
async fn sticky_live_round_trip() {
    let (pool, options, schema) = scratch_pool().await;

    sqlx::raw_sql(DDL)
        .execute(&pool)
        .await
        .expect("0150 migration applies cleanly");
    sqlx::raw_sql(DDL_UNCERTAINTY)
        .execute(&pool)
        .await
        .expect("0454 fence migration applies cleanly");
    sqlx::raw_sql(DDL_OLD_MESSAGES)
        .execute(&pool)
        .await
        .expect("0517 old messages migration applies cleanly");

    let now = now_ms();
    let (guild, held, burst, gone) = ("g-live", "c-held", "c-burst", "c-remove");

    let created = put_sticky(
        &pool,
        &PutSticky {
            guild_id: guild,
            channel_id: held,
            body: "held sticky",
            debounce_seconds: 300,
            enabled: true,
            actor_id: "admin-1",
            now_ms: now,
        },
    )
    .await
    .expect("put sticky");
    assert!(created);
    let row = get_sticky(&pool, guild, held)
        .await
        .expect("get sticky")
        .expect("row exists");
    assert_eq!((row.debounce_seconds, row.last_posted_at_ms), (300, None));

    let grant = claim_sticky_post(&pool, guild, held, "claim-1", now)
        .await
        .expect("first claim")
        .expect("never-posted sticky is due");
    assert_eq!(grant.body, "held sticky");
    assert_eq!(grant.previous_message_id, None);
    assert!(
        record_sticky_post(&pool, guild, held, "m-1", now, "claim-1")
            .await
            .expect("record")
    );
    assert!(
        claim_sticky_post(&pool, guild, held, "claim-2", now + 1_000)
            .await
            .expect("second claim")
            .is_none(),
        "1s after a 300s-debounce post the burst is held"
    );

    put_sticky(
        &pool,
        &PutSticky {
            guild_id: guild,
            channel_id: burst,
            body: "burst sticky",
            debounce_seconds: 1,
            enabled: true,
            actor_id: "admin-1",
            now_ms: now,
        },
    )
    .await
    .expect("put burst sticky");
    claim_sticky_post(&pool, guild, burst, "seed", now)
        .await
        .expect("seed claim")
        .expect("due");
    assert!(
        record_sticky_post(&pool, guild, burst, "m-old", now - 5_000, "seed")
            .await
            .expect("seed record")
    );
    let updated = put_sticky(
        &pool,
        &PutSticky {
            guild_id: guild,
            channel_id: burst,
            body: "burst sticky v2",
            debounce_seconds: 1,
            enabled: true,
            actor_id: "admin-2",
            now_ms: now,
        },
    )
    .await
    .expect("update burst sticky");
    assert!(!updated);
    let row = get_sticky(&pool, guild, burst)
        .await
        .expect("get")
        .expect("row");
    assert_eq!(row.body, "burst sticky v2");
    assert_eq!(row.last_message_id.as_deref(), Some("m-old"));

    let (win_a, win_b) = tokio::join!(
        claim_sticky_post(&pool, guild, burst, "race-a", now),
        claim_sticky_post(&pool, guild, burst, "race-b", now),
    );
    let winners = [win_a.expect("race-a"), win_b.expect("race-b")]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    assert_eq!(winners.len(), 1, "bursts coalesce to one re-post");
    assert_eq!(winners[0].body, "burst sticky v2");
    assert_eq!(winners[0].previous_message_id.as_deref(), Some("m-old"));

    put_sticky(
        &pool,
        &PutSticky {
            guild_id: guild,
            channel_id: gone,
            body: "gone sticky",
            debounce_seconds: 1,
            enabled: true,
            actor_id: "admin-1",
            now_ms: now,
        },
    )
    .await
    .expect("put remove sticky");
    assert!(claim_sticky_post(&pool, guild, gone, "doomed", now)
        .await
        .expect("doomed claim")
        .is_some());
    release_sticky_post(&pool, guild, gone, refused_post("doomed").await)
        .await
        .expect("release");
    let grant = claim_sticky_post(&pool, guild, gone, "retry", now)
        .await
        .expect("retry claim")
        .expect("released window is claimable");
    assert_eq!(grant.previous_message_id, None);
    assert!(
        record_sticky_post(&pool, guild, gone, "m-gone", now, "retry")
            .await
            .expect("record")
    );

    assert_eq!(
        delete_sticky(&pool, guild, gone).await.expect("delete"),
        RemoveOutcome::Removed {
            previous_message_id: Some("m-gone".to_owned())
        }
    );
    assert!(get_sticky(&pool, guild, gone).await.expect("get").is_none());
    assert_eq!(
        delete_sticky(&pool, guild, gone).await.expect("re-delete"),
        RemoveOutcome::Absent
    );

    for (action, outcome) in [
        (StickyAuditAction::Create, StickyAuditOutcome::Ok),
        (StickyAuditAction::Run, StickyAuditOutcome::Ok),
        (StickyAuditAction::Delete, StickyAuditOutcome::Absent),
    ] {
        audit_sticky(
            &pool,
            &StickyAudit {
                guild_id: guild,
                actor_id: Some("admin-1"),
                action,
                target_key: Some(held),
                outcome,
                reason: None,
                at_ms: now,
            },
        )
        .await
        .expect("audit");
    }
    let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM automation_audit_log")
        .fetch_one(&pool)
        .await
        .expect("count audits");
    assert_eq!(count, 3);

    cleanup(pool, options, schema).await;
}

#[tokio::test]
async fn sticky_live_legacy_upgrade() {
    let (pool, options, schema) = scratch_pool().await;
    sqlx::raw_sql(include_str!("fixtures/legacy_sticky.sql"))
        .execute(&pool)
        .await
        .expect("seed populated legacy TEXT timestamp schema");
    for _ in 0..2 {
        sqlx::raw_sql(DDL)
            .execute(&pool)
            .await
            .expect("upgrade legacy schema");
    }
    sqlx::raw_sql(DDL_UNCERTAINTY)
        .execute(&pool)
        .await
        .expect("fence migration applies to upgraded schema");
    sqlx::raw_sql(DDL_OLD_MESSAGES)
        .execute(&pool)
        .await
        .expect("0517 old messages migration applies cleanly");
    let (typed,): (i64,) = sqlx::query_as(
        "SELECT count(*) FROM information_schema.columns
         WHERE table_schema = $1 AND data_type = 'timestamp with time zone'
           AND ((table_name = 'sticky_messages'
                 AND column_name IN ('last_posted_at', 'created_at', 'updated_at', 'claimed_at'))
                OR (table_name = 'automation_audit_log' AND column_name = 'created_at'))",
    )
    .bind(&schema)
    .fetch_one(&pool)
    .await
    .expect("check all five upgraded timestamp types");
    if typed != 5 {
        cleanup(pool, options, schema).await;
        panic!("expected five converted timestamp columns, found {typed}");
    }

    const LEGACY_MS: i64 = 1_800_000_000_123;
    let (guild, posted, never) = ("g-legacy", "c-posted", "c-never");
    let row = get_sticky(&pool, guild, posted)
        .await
        .expect("read converted last_posted_at")
        .expect("legacy row retained");
    assert_eq!(row.body, "legacy sticky");
    assert_eq!(row.last_message_id.as_deref(), Some("m-legacy"));
    assert_eq!(row.last_posted_at_ms, Some(LEGACY_MS));
    assert!(matches!(
        decide_activity(Some(&row), false, true, true, LEGACY_MS + 5_000),
        ActivityDecision::Repost { .. }
    ));
    assert!(
        claim_sticky_post(&pool, guild, posted, "held", LEGACY_MS + 5_000)
            .await
            .expect("compare converted claimed_at")
            .is_none(),
        "active legacy claim remains fenced"
    );
    let grant = claim_sticky_post(&pool, guild, posted, "new-claim", LEGACY_MS + 60_000)
        .await
        .expect("claim at legacy expiry boundary")
        .expect("legacy claim expires at 60s");
    assert_eq!(grant.previous_message_id.as_deref(), Some("m-legacy"));
    assert!(record_sticky_post(
        &pool,
        guild,
        posted,
        "m-new",
        LEGACY_MS + 60_000,
        "new-claim"
    )
    .await
    .expect("record replacement on upgraded row"));
    assert!(!put_sticky(
        &pool,
        &PutSticky {
            guild_id: guild,
            channel_id: posted,
            body: "updated legacy sticky",
            debounce_seconds: 5,
            enabled: true,
            actor_id: "admin-new",
            now_ms: LEGACY_MS + 61_000,
        }
    )
    .await
    .expect("upsert timestamps on upgraded row"));
    let (created, updated): (i64, i64) = sqlx::query_as(
        "SELECT (extract(epoch from created_at) * 1000)::BIGINT,
                (extract(epoch from updated_at) * 1000)::BIGINT
         FROM sticky_messages WHERE guild_id = $1 AND channel_id = $2",
    )
    .bind(guild)
    .bind(posted)
    .fetch_one(&pool)
    .await
    .expect("creation timestamp preserved and update advanced");
    assert_eq!((created, updated), (LEGACY_MS, LEGACY_MS + 61_000));

    let row = get_sticky(&pool, guild, never)
        .await
        .expect("get never-posted")
        .expect("row");
    assert_eq!(row.last_posted_at_ms, None);
    assert!(claim_sticky_post(&pool, guild, never, "first", LEGACY_MS)
        .await
        .expect("NULL legacy timestamps survive conversion")
        .is_some());
    assert_eq!(
        delete_sticky(&pool, guild, never)
            .await
            .expect("remove legacy sticky"),
        RemoveOutcome::Removed {
            previous_message_id: None
        }
    );
    assert!(get_sticky(&pool, guild, never)
        .await
        .expect("removed")
        .is_none());

    let (audit_at,): (i64,) = sqlx::query_as(
        "SELECT (extract(epoch from created_at) * 1000)::BIGINT
         FROM automation_audit_log WHERE id = 'a-legacy'",
    )
    .fetch_one(&pool)
    .await
    .expect("read upgraded offset-bearing audit timestamp");
    assert_eq!(audit_at, LEGACY_MS);
    audit_sticky(
        &pool,
        &StickyAudit {
            guild_id: guild,
            actor_id: None,
            action: StickyAuditAction::Run,
            target_key: Some(posted),
            outcome: StickyAuditOutcome::Ok,
            reason: None,
            at_ms: LEGACY_MS + 60_000,
        },
    )
    .await
    .expect("append audit on upgraded schema");
    let (count,): (i64,) = sqlx::query_as("SELECT count(*) FROM automation_audit_log")
        .fetch_one(&pool)
        .await
        .expect("old and new audits coexist");
    assert_eq!(count, 2);
    cleanup(pool, options, schema).await;
}

#[tokio::test]
async fn sticky_live_uncertainty_fence() {
    let (pool, options, schema) = scratch_pool().await;
    sqlx::raw_sql(DDL)
        .execute(&pool)
        .await
        .expect("0150 migration applies cleanly");
    sqlx::raw_sql(DDL_UNCERTAINTY)
        .execute(&pool)
        .await
        .expect("0454 fence migration applies cleanly");
    sqlx::raw_sql(DDL_OLD_MESSAGES)
        .execute(&pool)
        .await
        .expect("0517 old messages migration applies cleanly");

    let now = now_ms();
    let (guild, channel) = ("g-fence", "c-fence");
    assert!(put_sticky(
        &pool,
        &PutSticky {
            guild_id: guild,
            channel_id: channel,
            body: "fenced sticky",
            debounce_seconds: 1,
            enabled: true,
            actor_id: "admin-1",
            now_ms: now,
        },
    )
    .await
    .expect("put sticky"));

    assert!(claim_sticky_post(&pool, guild, channel, "first", now)
        .await
        .expect("first claim")
        .is_some());
    let start = async |token: &str, lock: &str| {
        start_sticky_post(&pool, guild, channel, token, lock)
            .await
            .expect("start the post")
    };
    let mut change = pool.begin().await.expect("change");
    sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended('change', 0))")
        .execute(&mut *change)
        .await
        .expect("lock");
    assert!(
        !start("first", "change").await,
        "someone changes the sticky"
    );
    change.commit().await.expect("end the change");
    assert!(
        claim_sticky_post(&pool, guild, channel, "early", now + 9_999)
            .await
            .expect("probe during the wait")
            .is_none(),
        "the first attempt can still wait for the send lane"
    );
    assert!(
        claim_sticky_post(&pool, guild, channel, "second", now + 10_000)
            .await
            .expect("probe after the wait")
            .is_some(),
        "a claim whose post never left ends"
    );
    assert!(!start("first", "change").await, "the claim has moved on");
    assert!(start("second", "change").await);
    assert!(
        !start("second", "change").await,
        "a fenced claim does not start twice"
    );
    assert!(
        claim_sticky_post(&pool, guild, channel, "lease-probe", now + 120_000)
            .await
            .expect("probe past lease expiry")
            .is_none(),
        "uncertainty survives lease expiry"
    );

    release_sticky_post(&pool, guild, channel, refused_post("second").await)
        .await
        .expect("release");
    assert!(claim_sticky_post(&pool, guild, channel, "retry", now)
        .await
        .expect("retry claim")
        .is_some());

    assert!(
        record_sticky_post(&pool, guild, channel, "m-1", now, "retry")
            .await
            .expect("record")
    );

    mark_sticky_delivery_uncertain(&pool, guild, channel, "retry")
        .await
        .expect("re-arm fence");
    assert!(
        claim_sticky_post(&pool, guild, channel, "fenced", now + 120_000)
            .await
            .expect("fenced probe")
            .is_none(),
        "re-armed fence holds past debounce and lease"
    );
    assert!(!put_sticky(
        &pool,
        &PutSticky {
            guild_id: guild,
            channel_id: channel,
            body: "fenced sticky v2",
            debounce_seconds: 1,
            enabled: true,
            actor_id: "admin-2",
            now_ms: now + 120_000,
        },
    )
    .await
    .expect("admin update"));
    assert!(
        claim_sticky_post(&pool, guild, channel, "after-admin", now + 120_000)
            .await
            .expect("post-admin claim")
            .is_some(),
        "administrator reconfigure resets the fence"
    );

    cleanup(pool, options, schema).await;
}

/// Posts that did not become the sticky lock it until the last of them is gone.
#[tokio::test]
async fn sticky_live_lock_ends_with_the_last_unwanted_post() {
    let (pool, options, schema) = scratch_pool().await;
    for ddl in [DDL, DDL_UNCERTAINTY, DDL_OLD_MESSAGES] {
        sqlx::raw_sql(ddl).execute(&pool).await.unwrap();
    }
    let (guild, channel) = ("1", "3333");
    let (first, second) = (gone(channel, "11").await, gone(channel, "12").await);
    let sticky = PutSticky {
        guild_id: guild,
        channel_id: channel,
        body: "rules",
        debounce_seconds: 1,
        enabled: true,
        actor_id: "admin",
        now_ms: now_ms(),
    };
    put_sticky(&pool, &sticky).await.unwrap();
    // It is long after every lease.
    let claim = async |token: &str| {
        claim_sticky_post(&pool, guild, channel, token, now_ms() + 120_000)
            .await
            .unwrap()
            .is_some()
    };
    let unwanted = async |message: &str, token: &str| {
        let post = settle_sticky_post(&pool, guild, channel, message, token)
            .await
            .unwrap();
        assert_ne!(post, UnconfirmedPost::IsSticky);
    };
    let end = async |gone: &GoneSticky| finish_sticky_cleanup(&pool, guild, gone).await.unwrap();

    assert!(claim("first").await);
    unwanted("11", "first").await;
    // The bot asks again, because it did not get the answer.
    unwanted("11", "first").await;
    unwanted("12", "second").await;
    assert!(!claim("early").await);
    assert!(end(&second).await.should_repost);
    assert!(end(&second).await.should_repost);
    assert!(!claim("early").await, "the first post is still there");
    assert!(!end(&first).await.should_repost);

    assert!(claim("newer").await);
    end(&first).await;
    end(&second).await;
    assert!(!claim("late").await, "an old clean-up ended a newer lock");
    let late_save = record_sticky_post(&pool, guild, channel, "11", now_ms(), "first");
    assert!(!late_save.await.unwrap());
    assert!(
        record_sticky_post(&pool, guild, channel, "13", now_ms(), "newer")
            .await
            .unwrap()
    );
    unwanted("12", "second").await;
    assert!(claim("next").await, "the current sticky is below that post");

    cleanup(pool, options, schema).await;
}
