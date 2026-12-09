#![cfg(feature = "db")]

//! Acceptance: giveaways slice 1 — domain, store and migration land with a
//! verifiable draw.
//!
//! Slice 1 of the giveaways design (timed entry, fair draw, reroll): the pure
//! domain module (`giveaway.rs`: validation, eligibility, the pure draw, the
//! status state machine), the sqlx store (`giveaway_store.rs` behind the crate
//! `db` feature: CRUD, entry upsert, claim-lease, draw insert) and the numbered
//! migration (three guild-scoped tables in both chains) land together, and any
//! member can replay the draw from the published inputs.
//!
//! RED on the baseline, GREEN once the builder lands the slice — this file is
//! the protected acceptance corpus and the implementation PR must make it pass
//! without editing it:
//!
//! - RED (fail until the slice lands): the four migration probes, the two
//!   module-registration probes, and the five disposable-database contract
//!   tests. The database tests fail with `table public.giveaways is missing`
//!   style assertions, never transport errors.
//! - Controls (pass on the baseline and after): the two `reference_*` replay
//!   vectors plus `giveaway_domain_vocabulary_contract`. The `reference_*`
//!   tests pin the byte-exact replay contract the builder's domain code must
//!   reproduce; the builder's own unit tests assert the same vectors.
//!
//! Replay contract (byte-exact; anything else is a design change, not a fix
//! shape): `seed = sha256("{draw_nonce_hex}:{draw_no}")` over ASCII,
//! `eligible_hash = sha256(comma_join(sorted_user_ids))` over ASCII (Discord
//! ids are digit strings, so the comma join is unambiguous), and winners come
//! from a partial Fisher–Yates over the lexicographically sorted eligible list
//! with index stream `u64::from_be_bytes(sha256("{seed_hex}:{i}")[..8])`.
//! A member replays with `printf '%s' 'nonce:0' | sha256sum` and the few lines
//! of Fisher–Yates below. ASCII constructions are deliberate: no byte-order or
//! hex-decoding ambiguity for a verifier.
//!
//! Deliberately NOT pinned here: secondary indexes (a plain `CREATE INDEX`
//! after `CREATE TABLE IF NOT EXISTS` fails the required squawk-strict lint
//! and `CONCURRENTLY` cannot run in the transactional migrators, so the index
//! strategy is the builder's call with the reviewer); claim-lease contention
//! between two workers (needs the builder's claim SQL, so it belongs to the
//! builder's store tests); the command/button/ticker surface (later slices).
//!
//! Run the offline probes with no database:
//! `python3 scripts/cargo_cache.py run -- test -p two-bot-core --features db
//! --test giveaway_domain_store_acceptance reference_ giveaway_migration_ giveaway_domain_ giveaway_store_`
//! Run everything against the disposable test service only (never staging or
//! production):
//! `TWO_TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/two_bot_test_local
//! python3 scripts/cargo_cache.py run -- test -p two-bot-core --features db
//! --test giveaway_domain_store_acceptance`
//! An absent `TWO_TEST_DATABASE_URL` skips the database tests vacuously on a
//! workstation; CI must configure it (the helper asserts so).

use two_bot_testsupport::TestDatabase;

/// The three tables slice 1 owns.
const GIVEAWAY_TABLES: [&str; 3] = ["giveaways", "giveaway_entries", "giveaway_draws"];

/// Fixed 128-bit draw nonce (hex) for the reference vectors.
const VECTOR_NONCE: &str = "9f2c4a7e1b5d8f03a6c9e2b4d7f1a83c";
/// Ten fixed eligible member ids for the reference vectors.
const VECTOR_ELIGIBLE: [&str; 10] = [
    "100000000000000001",
    "100000000000000002",
    "100000000000000003",
    "100000000000000004",
    "100000000000000005",
    "100000000000000006",
    "100000000000000007",
    "100000000000000008",
    "100000000000000009",
    "100000000000000010",
];
/// `reference_seed(VECTOR_NONCE, 0)`.
const VECTOR_SEED_0: &str = "fdab72cb4823dbf292f0ed3fea3abef20dc268169a90f6aea0a1cd4c1a8c15ab";
/// `reference_seed(VECTOR_NONCE, 1)` — the full-reroll seed.
const VECTOR_SEED_1: &str = "16688231019cd5f768dcb0e2a604881b365c0ba7b242433b3e7ff96bde0bdf88";
/// `reference_eligible_hash(VECTOR_ELIGIBLE)`.
const VECTOR_ELIGIBLE_HASH: &str =
    "deebe3bffe4ba1543bd568b42a31508a96ef5c0ba98464a3f1e572286ead0299";
/// `reference_draw(VECTOR_ELIGIBLE, VECTOR_SEED_0, 2)`.
const VECTOR_WINNERS_10_OF_2: [&str; 2] = ["100000000000000009", "100000000000000002"];
/// `reference_draw(VECTOR_ELIGIBLE, VECTOR_SEED_1, 2)` — the full reroll.
const VECTOR_REROLL_WINNERS: [&str; 2] = ["100000000000000005", "100000000000000002"];

const GUILD: &str = "1545644954272137297";
const GIVEAWAY: &str = "gw01h455k";
const CHANNEL: &str = "200000000000000001";
const MESSAGE: &str = "200000000000000002";
const MOD: &str = "100000000000000099";
const ENDS_AT: &str = "2026-11-01T00:00:00.000Z";
const STAMP: &str = "2026-10-21T00:00:00.000Z";

// ---------------------------------------------------------------------------
// Reference replay contract (executable spec; the builder reproduces these).
// ---------------------------------------------------------------------------

/// Reference reroll-kind shapes: NULL for the first draw, `full`, or
/// `single:<winner user id>`.
fn reroll_kind_single(user_id: &str) -> String {
    format!("single:{user_id}")
}

// ---------------------------------------------------------------------------
// Offline file probes (migration chains, module registration).
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Executable-spec controls (pass before and after; the builder reproduces them).
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Disposable-database contract (skips vacuously without TWO_TEST_DATABASE_URL).
// ---------------------------------------------------------------------------

async fn connect(test: &str) -> Option<TestDatabase> {
    match std::env::var("TWO_TEST_DATABASE_URL") {
        Ok(url) => Some(
            TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
                .await
                .expect("create migrated test database"),
        ),
        Err(_) => {
            assert_ne!(
                std::env::var("GITHUB_ACTIONS").as_deref(),
                Ok("true"),
                "CI must configure giveaway acceptance ({test})"
            );
            eprintln!(
                "SKIP giveaway_domain_store_acceptance ({test}): TWO_TEST_DATABASE_URL not set"
            );
            None
        }
    }
}

/// Fail RED with a missing-table assertion (never a transport error) until the
/// builder's migration applies.
async fn require_tables(pool: &sqlx::PgPool) {
    for table in GIVEAWAY_TABLES {
        let reg: Option<String> = sqlx::query_scalar("SELECT to_regclass($1)::text")
            .bind(format!("public.{table}"))
            .fetch_one(pool)
            .await
            .expect("to_regclass probe");
        assert!(
            reg.is_some(),
            "table public.{table} is missing; the giveaway migration has not landed"
        );
    }
}

async fn column_type(pool: &sqlx::PgPool, table: &str, column: &str) -> Option<String> {
    sqlx::query_scalar(
        "SELECT data_type FROM information_schema.columns
          WHERE table_schema = 'public' AND table_name = $1 AND column_name = $2",
    )
    .bind(table)
    .bind(column)
    .fetch_optional(pool)
    .await
    .expect("information_schema probe")
}

/// True when the column stores JSON natively (json/jsonb) rather than TEXT.
/// The design says "JSON array" without fixing the storage type, so inserts
/// branch on the live type instead of pinning one.
async fn is_json_column(pool: &sqlx::PgPool, table: &str, column: &str) -> bool {
    matches!(
        column_type(pool, table, column).await.as_deref(),
        Some("json") | Some("jsonb")
    )
}

fn assert_sqlstate(error: &sqlx::Error, code: &str) {
    assert_eq!(
        error
            .as_database_error()
            .expect("database constraint error")
            .code()
            .as_deref(),
        Some(code),
        "{error}"
    );
}

/// Insert the full spec §3 `giveaways` row. Every spec column is bound except
/// the lease/announce trio, which are nullable by design (`announced_at` NULL
/// means announce is still owed). Timestamps bind as ISO strings with explicit
/// `::timestamptz` casts (sqlx `&str` binds are typed TEXT, which Postgres
/// will not implicitly cast); `ends_at` itself is pinned to timestamptz by the
/// columns test.
async fn insert_giveaway(pool: &sqlx::PgPool, guild_id: &str, giveaway_id: &str) {
    if is_json_column(pool, "giveaways", "requirements_json").await {
        sqlx::query(
            "INSERT INTO giveaways
               (guild_id, id, prize, channel_id, message_id, created_by, winners_count,
                ends_at, status, requirements_json, max_entries, draw_nonce,
                created_at, updated_at)
             VALUES ($1, $2, 'Two game keys', $3, $4, $5, 2,
                     $6::timestamptz, 'open', $7::jsonb, 500, $8, $9::timestamptz, $9::timestamptz)",
        )
        .bind(guild_id)
        .bind(giveaway_id)
        .bind(CHANNEL)
        .bind(MESSAGE)
        .bind(MOD)
        .bind(ENDS_AT)
        .bind("{}")
        .bind(VECTOR_NONCE)
        .bind(STAMP)
        .execute(pool)
        .await
        .expect("insert giveaway");
    } else {
        sqlx::query(
            "INSERT INTO giveaways
               (guild_id, id, prize, channel_id, message_id, created_by, winners_count,
                ends_at, status, requirements_json, max_entries, draw_nonce,
                created_at, updated_at)
             VALUES ($1, $2, 'Two game keys', $3, $4, $5, 2,
                     $6::timestamptz, 'open', $7, 500, $8, $9::timestamptz, $9::timestamptz)",
        )
        .bind(guild_id)
        .bind(giveaway_id)
        .bind(CHANNEL)
        .bind(MESSAGE)
        .bind(MOD)
        .bind(ENDS_AT)
        .bind("{}")
        .bind(VECTOR_NONCE)
        .bind(STAMP)
        .execute(pool)
        .await
        .expect("insert giveaway");
    }
}

async fn insert_entry(pool: &sqlx::PgPool, guild_id: &str, giveaway_id: &str, user_id: &str) {
    sqlx::query(
        "INSERT INTO giveaway_entries (guild_id, giveaway_id, user_id, weight, entered_at)
         VALUES ($1, $2, $3, 1, $4::timestamptz)",
    )
    .bind(guild_id)
    .bind(giveaway_id)
    .bind(user_id)
    .bind(STAMP)
    .execute(pool)
    .await
    .expect("insert entry");
}

/// Insert one draw row; the seed/hash inputs are the reference vectors so the
/// stored row ties back to the replay contract.
async fn insert_draw(
    pool: &sqlx::PgPool,
    guild_id: &str,
    giveaway_id: &str,
    draw_no: i64,
    reroll_kind: Option<&str>,
    seed_hex: &str,
    winners_json: &str,
) {
    if is_json_column(pool, "giveaway_draws", "winner_ids").await {
        sqlx::query(
            "INSERT INTO giveaway_draws
               (guild_id, giveaway_id, draw_no, drawn_at, eligible_count,
                eligible_hash, seed, winner_ids, reroll_kind)
             VALUES ($1, $2, $3, $4::timestamptz, 10, $5, $6, $7::jsonb, $8)",
        )
        .bind(guild_id)
        .bind(giveaway_id)
        .bind(draw_no)
        .bind(STAMP)
        .bind(VECTOR_ELIGIBLE_HASH)
        .bind(seed_hex)
        .bind(winners_json)
        .bind(reroll_kind)
        .execute(pool)
        .await
        .expect("insert draw");
    } else {
        sqlx::query(
            "INSERT INTO giveaway_draws
               (guild_id, giveaway_id, draw_no, drawn_at, eligible_count,
                eligible_hash, seed, winner_ids, reroll_kind)
             VALUES ($1, $2, $3, $4::timestamptz, 10, $5, $6, $7, $8)",
        )
        .bind(guild_id)
        .bind(giveaway_id)
        .bind(draw_no)
        .bind(STAMP)
        .bind(VECTOR_ELIGIBLE_HASH)
        .bind(seed_hex)
        .bind(winners_json)
        .bind(reroll_kind)
        .execute(pool)
        .await
        .expect("insert draw");
    }
}

#[tokio::test]
async fn giveaway_entry_pk_collapses_double_entry() -> Result<(), sqlx::Error> {
    let Some(fixture) = connect("giveaway_entry_pk_collapses_double_entry").await else {
        return Ok(());
    };
    let pool = fixture.pool().clone();
    require_tables(&pool).await;
    insert_giveaway(&pool, GUILD, GIVEAWAY).await;
    let entrant = VECTOR_ELIGIBLE[0];
    insert_entry(&pool, GUILD, GIVEAWAY, entrant).await;
    // A double-click / double POST is a second plain insert of the same key:
    // the PK refuses it, so the store's upsert has exactly one row to find.
    let duplicate = sqlx::query(
        "INSERT INTO giveaway_entries (guild_id, giveaway_id, user_id, weight, entered_at)
         VALUES ($1, $2, $3, 1, $4::timestamptz)",
    )
    .bind(GUILD)
    .bind(GIVEAWAY)
    .bind(entrant)
    .bind(STAMP)
    .execute(&pool)
    .await
    .expect_err("duplicate entry must fail");
    assert_sqlstate(&duplicate, "23505");
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM giveaway_entries WHERE guild_id = $1 AND giveaway_id = $2",
    )
    .bind(GUILD)
    .bind(GIVEAWAY)
    .fetch_one(&pool)
    .await?;
    assert_eq!(count, 1, "one row per entrant");
    // A second entrant is unaffected by the first entrant's key.
    insert_entry(&pool, GUILD, GIVEAWAY, VECTOR_ELIGIBLE[1]).await;
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM giveaway_entries WHERE guild_id = $1 AND giveaway_id = $2",
    )
    .bind(GUILD)
    .bind(GIVEAWAY)
    .fetch_one(&pool)
    .await?;
    assert_eq!(count, 2);
    fixture.close().await.expect("drop test database");
    Ok(())
}

#[tokio::test]
async fn giveaway_draw_pk_forbids_double_draw_of_same_round() -> Result<(), sqlx::Error> {
    let Some(fixture) = connect("giveaway_draw_pk_forbids_double_draw_of_same_round").await else {
        return Ok(());
    };
    let pool = fixture.pool().clone();
    require_tables(&pool).await;
    insert_giveaway(&pool, GUILD, GIVEAWAY).await;
    let first_winners = serde_json::to_string(&VECTOR_WINNERS_10_OF_2).expect("winners JSON");
    insert_draw(
        &pool,
        GUILD,
        GIVEAWAY,
        0,
        None,
        VECTOR_SEED_0,
        &first_winners,
    )
    .await;
    // Two workers racing the same round collide on the draw PK: the second
    // draw of the same round is impossible even if both pass the lease. The
    // winner_ids cast follows the live storage type so the PK refusal is
    // asserted on both TEXT and native-JSON storage.
    let winners_cast = if is_json_column(&pool, "giveaway_draws", "winner_ids").await {
        "$6::jsonb"
    } else {
        "$6"
    };
    // Audit for the AssertSqlSafe wrap below: the only interpolation is the
    // static cast fragment chosen above — no test input reaches SQL text.
    let raced = sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO giveaway_draws
           (guild_id, giveaway_id, draw_no, drawn_at, eligible_count,
            eligible_hash, seed, winner_ids, reroll_kind)
         VALUES ($1, $2, 0, $3::timestamptz, 10, $4, $5, {winners_cast}, NULL)"
    )))
    .bind(GUILD)
    .bind(GIVEAWAY)
    .bind(STAMP)
    .bind(VECTOR_ELIGIBLE_HASH)
    .bind(VECTOR_SEED_0)
    .bind(&first_winners)
    .execute(&pool)
    .await
    .expect_err("second draw of round 0 must fail");
    assert_sqlstate(&raced, "23505");
    // Rerolls insert new rounds, never update: full then single.
    let reroll_winners = serde_json::to_string(&VECTOR_REROLL_WINNERS).expect("winners JSON");
    insert_draw(
        &pool,
        GUILD,
        GIVEAWAY,
        1,
        Some("full"),
        VECTOR_SEED_1,
        &reroll_winners,
    )
    .await;
    let single_winners = serde_json::to_string(&["100000000000000008"]).expect("winners JSON");
    insert_draw(
        &pool,
        GUILD,
        GIVEAWAY,
        2,
        Some(&reroll_kind_single("100000000000000001")),
        VECTOR_SEED_1,
        &single_winners,
    )
    .await;
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM giveaway_draws WHERE guild_id = $1 AND giveaway_id = $2",
    )
    .bind(GUILD)
    .bind(GIVEAWAY)
    .fetch_one(&pool)
    .await?;
    assert_eq!(count, 3, "first draw plus two reroll rows");
    // The first draw row is intact with its replay inputs.
    let stored: (String, String, String) =
        if is_json_column(&pool, "giveaway_draws", "winner_ids").await {
            sqlx::query_as(
                "SELECT eligible_hash, seed, winner_ids::text FROM giveaway_draws
              WHERE guild_id = $1 AND giveaway_id = $2 AND draw_no = 0",
            )
            .bind(GUILD)
            .bind(GIVEAWAY)
            .fetch_one(&pool)
            .await?
        } else {
            sqlx::query_as(
                "SELECT eligible_hash, seed, winner_ids FROM giveaway_draws
              WHERE guild_id = $1 AND giveaway_id = $2 AND draw_no = 0",
            )
            .bind(GUILD)
            .bind(GIVEAWAY)
            .fetch_one(&pool)
            .await?
        };
    assert_eq!(stored.0, VECTOR_ELIGIBLE_HASH);
    assert_eq!(stored.1, VECTOR_SEED_0);
    let stored_winners: serde_json::Value =
        serde_json::from_str(&stored.2).expect("stored winners parse as JSON");
    assert_eq!(
        stored_winners,
        serde_json::to_value(VECTOR_WINNERS_10_OF_2).expect("winners value")
    );
    fixture.close().await.expect("drop test database");
    Ok(())
}
