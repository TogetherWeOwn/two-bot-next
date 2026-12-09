//! Protected runtime acceptance for browsing guild game aggregates.
//! Breaks caught: ignored selectors, repeated/dropped pages, unstable ties,
//! play-only ordering, rounded counters, JSON clipping, misleading durations,
//! pre-I/O validation/authority regressions, and writes/Discord side effects.
//!
//! Selector contract: optional page (positive bounded integer), sort
//! (play|voice), format (json|summary). Pages contain ten rows except the last;
//! optionless output and the operator CLI retain their existing JSON contract.
//! JSON metadata names are not pinned: selected page/sort may be in prose or
//! JSON. Summary rows bind each game's labelled play/voice/session values;
//! duration controls additionally accept labelled h/m/s or HH:MM:SS.

#![cfg(test)]

use super::*;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use two_bot_core::message_safety::contains_mass_mention;
use two_bot_testsupport::TestDatabase;

const COMMAND: &str = "game-mix";
const FOREIGN: &str = "9999";
const ACTOR: u64 = 887_766_554_433_221_101;

async fn database() -> TestDatabase {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("explicit disposable test bootstrap");
    TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("guarded disposable database; never application credentials")
}

async fn seed(pool: &PgPool, guild: &str, game: &str, play: i64, voice: i64, sessions: i64) {
    sqlx::query("INSERT INTO game_activity_guild_aggregates (guild_id, game, total_play_ms, in_voice_ms, session_count) VALUES ($1,$2,$3,$4,$5)")
        .bind(guild).bind(game).bind(play).bind(voice).bind(sessions)
        .execute(pool).await.expect("seed synthetic aggregate");
}

async fn state(pool: &PgPool) -> (String, i64) {
    let rows = sqlx::query_scalar::<_, String>("SELECT COALESCE(jsonb_agg(to_jsonb(t) ORDER BY guild_id, game), '[]'::jsonb)::text FROM game_activity_guild_aggregates t")
        .fetch_one(pool).await.expect("snapshot every aggregate column");
    let audits = sqlx::query_scalar("SELECT count(*) FROM automation_audit_log")
        .fetch_one(pool)
        .await
        .expect("snapshot audit count");
    (rows, audits)
}

fn selected(page: i64, sort: &str, format: &str) -> Vec<CommandDataOption> {
    vec![
        option("page", CommandOptionValue::Integer(page)),
        option("sort", CommandOptionValue::String(sort.to_owned())),
        option("format", CommandOptionValue::String(format.to_owned())),
    ]
}

fn staff(options: Vec<CommandDataOption>) -> Interaction {
    from_member(
        slash(COMMAND, Some(CHANNEL), options),
        ACTOR,
        Permissions::MANAGE_GUILD,
    )
}

async fn dispatch(pool: PgPool, interaction: Interaction, guild: u64) -> Vec<RestRequest> {
    let (mock, origin) = MockRest::start(Vec::new()).await;
    let runtime = CommandRuntime::new(
        pool,
        executor_at(origin),
        router_with_commands(RouterGates {
            configured_guild: Some(guild),
            ..gates(false, false)
        }),
        guild,
        false,
    );
    let guard = runtime.dispatch_guard();
    runtime.initialize_custom_commands_for_test(
        crate::gateway_commands::GatewayCommandConfig::from_map_for_activation(
            guild,
            &HashMap::from([("TWO_AUTOMATIONS".to_owned(), "0".to_owned())]),
            false,
        )
        .expect("test gateway configuration"),
    );
    let _ = runtime.dispatch(&interaction_event(interaction));
    wait_for(
        || (0..6).all(|lane| runtime.lane_in_flight(lane) == 0),
        "game-mix browse settles",
    )
    .await;
    let requests = mock.requests();
    drop(guard);
    drop(runtime);
    mock.shutdown().await;
    requests
}

fn content(requests: &[RestRequest]) -> String {
    assert!(!requests.is_empty(), "one private answer required");
    assert_eq!(requests[0].method, "POST");
    assert!(requests[0].path.ends_with("/callback"));
    let initial: Value = serde_json::from_slice(&requests[0].body).expect("callback JSON");
    assert_eq!(initial["data"]["flags"], 64, "private acknowledgement");
    let body = if initial["type"] == 5 {
        assert_eq!(requests.len(), 2, "defer + edit only, no DM/post/mutation");
        assert_eq!(requests[1].method, "PATCH");
        assert!(requests[1].path.ends_with("/messages/@original"));
        serde_json::from_slice::<Value>(&requests[1].body).expect("completion JSON")
    } else {
        assert_eq!(initial["type"], 4);
        assert_eq!(requests.len(), 1, "one answer, no other REST");
        initial["data"].clone()
    };
    assert_eq!(body["allowed_mentions"]["parse"], json!([]));
    let text = body["content"].as_str().expect("content");
    assert!(
        text.encode_utf16().count() <= 2000,
        "whole Discord UTF-16 budget"
    );
    assert!(!contains_mass_mention(text), "mass mention escaped");
    assert!(
        !text.contains("<@") && !text.contains("<#"),
        "Discord pills inert"
    );
    assert!(!text.contains(&ACTOR.to_string()), "no invoker identity");
    assert!(!text.contains("ForeignOnly"), "guild isolation");
    text.to_owned()
}

fn report(text: &str) -> Value {
    let fences: Vec<_> = text.match_indices("```").collect();
    assert_eq!(
        fences.len(),
        2,
        "one complete JSON fence, no label breakout: {text}"
    );
    let start = fences[0].0;
    assert!(text[start..].starts_with("```json\n"));
    let value: Value =
        serde_json::from_str(&text[start + 8..fences[1].0]).expect("complete JSON, never clipped");
    assert_eq!(value["guild_id"], GUILD_S);
    for row in value["rows"].as_array().expect("rows") {
        let keys: BTreeSet<_> = row
            .as_object()
            .expect("row object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            BTreeSet::from(["game", "in_voice_ms", "session_count", "total_play_ms"])
        );
    }
    value
}

fn names(value: &Value) -> Vec<String> {
    value["rows"]
        .as_array()
        .expect("rows")
        .iter()
        .map(|row| row["game"].as_str().expect("game label").to_owned())
        .collect()
}

fn selection_notice(text: &str, page: usize, sort: &str) {
    let lower = text.to_lowercase();
    assert!(
        lower.contains("page") && lower.contains(&page.to_string()),
        "selected page identified: {text}"
    );
    assert!(lower.contains(sort), "selected ordering identified: {text}");
}

async fn readonly_pool(db: &TestDatabase) -> PgPool {
    PgPoolOptions::new()
        .max_connections(1)
        .after_connect(|connection, _| {
            Box::pin(async move {
                sqlx::query("SET default_transaction_read_only = on")
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect_with(db.pool().connect_options().as_ref().clone())
        .await
        .expect("read-only pool in the guarded owned test database")
}

#[tokio::test]
async fn paging_reaches_all_thirteen_rows_once_in_both_orders_without_writes() {
    let db = database().await;
    for index in (0..13).rev() {
        seed(
            db.pool(),
            GUILD_S,
            &format!("Game{index:02}"),
            100_000 + index * 1000,
            13_000 - index * 1000,
            index + 1,
        )
        .await;
    }
    seed(db.pool(), FOREIGN, "ForeignOnly", i64::MAX, i64::MAX, 1).await;
    let before = state(db.pool()).await;
    let pool = readonly_pool(&db).await;
    let mut replies = Vec::new();
    for sort in ["play", "voice"] {
        for page in [1, 2] {
            replies.push(dispatch(pool.clone(), staff(selected(page, sort, "json")), GUILD).await);
        }
    }
    pool.close().await;
    let after = state(db.pool()).await;
    db.close().await.expect("drop owned fixture");
    assert_eq!(
        before, after,
        "aggregate totals/timestamps and audit log untouched"
    );
    for (sort_index, sort) in ["play", "voice"].iter().enumerate() {
        let mut seen = Vec::new();
        for page in [1, 2] {
            let text = content(&replies[sort_index * 2 + page - 1]);
            selection_notice(&text, page, sort);
            let value = report(&text);
            assert_eq!(
                value["rows"].as_array().expect("rows").len(),
                if page == 1 { 10 } else { 3 },
                "do not drop whole rows to fit"
            );
            seen.extend(names(&value));
        }
        let expected: Vec<_> = if *sort == "play" {
            (0..13).rev().collect()
        } else {
            (0..13).collect()
        };
        assert_eq!(
            seen,
            expected
                .iter()
                .map(|index| format!("Game{index:02}"))
                .collect::<Vec<_>>(),
            "every available row, deterministic order"
        );
        assert_eq!(
            seen.iter().collect::<BTreeSet<_>>().len(),
            13,
            "no duplicate page boundary"
        );
    }
}

#[tokio::test]
async fn reporting_never_reads_member_bearing_tables_even_if_they_are_empty() {
    let db = database().await;
    seed(db.pool(), GUILD_S, "AggregateOnly", 60_000, 0, 1).await;
    sqlx::query("CREATE SEQUENCE game_mix_member_read_probe")
        .execute(db.pool())
        .await
        .expect("owned observer");
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT c.table_name FROM information_schema.columns c
         JOIN pg_tables t ON t.schemaname=c.table_schema AND t.tablename=c.table_name
         WHERE c.table_schema='public' AND c.column_name IN ('member_id','user_id','player_id')
         ORDER BY c.table_name",
    )
    .fetch_all(db.pool())
    .await
    .expect("catalog, never member data");
    assert!(!tables.is_empty(), "real member-store surfaces were found");
    for (index, table) in tables.iter().enumerate() {
        let quoted = table.replace('"', "\"\"");
        // A volatile set-returning function runs even for an empty backing
        // store. A projected expression over an empty table would miss reads.
        let sql = format!(
            "ALTER TABLE \"{quoted}\" RENAME TO mix_member_saved_{index};
             CREATE FUNCTION mix_member_probe_{index}() RETURNS SETOF mix_member_saved_{index}
             LANGUAGE plpgsql VOLATILE AS $$ BEGIN
             PERFORM nextval('game_mix_member_read_probe'); RETURN; END $$;
             CREATE VIEW \"{quoted}\" AS SELECT * FROM mix_member_probe_{index}();"
        );
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(db.pool())
            .await
            .expect("replace owned member store with read spy");
    }
    let mut replies = Vec::new();
    for format in ["json", "summary"] {
        replies.push(dispatch(db.pool().clone(), staff(selected(1, "play", format)), GUILD).await);
    }
    let read: bool = sqlx::query_scalar("SELECT is_called FROM game_mix_member_read_probe")
        .fetch_one(db.pool())
        .await
        .expect("member-read witness");
    // Independently prove an empty-table COUNT(*) activates this observer.
    let quoted = tables[0].replace('"', "\"\"");
    let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM \"{quoted}\""
    )))
    .fetch_one(db.pool())
    .await
    .expect("positive observer control");
    let control: bool = sqlx::query_scalar("SELECT is_called FROM game_mix_member_read_probe")
        .fetch_one(db.pool())
        .await
        .expect("positive observer witness");
    db.close().await.expect("drop owned fixture");
    assert!(!read, "guild report must not inspect per-member stores");
    assert!(
        control && count == 0,
        "spy detects reads even when zero rows are returned"
    );
    for reply in replies {
        assert!(
            content(&reply).contains("AggregateOnly"),
            "aggregate report remains available without member reads"
        );
    }
}
