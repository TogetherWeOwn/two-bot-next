#![cfg(feature = "db")]

//! Store proof for giveaways slice 1, on the disposable test database only.
//! Create an empty two_bot_test_local bootstrap as described in
//! CONTRIBUTING.md, then run:
//! TWO_TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/two_bot_test_local \
//! python3 scripts/cargo_cache.py run -- test -p two-bot-core --features db --test giveaway_store
//! No DATABASE_URL or inherited application credentials are consulted; an
//! absent TWO_TEST_DATABASE_URL skips vacuously on a workstation while CI
//! must configure it (the helper asserts so).
//!
//! Covers what the protected `giveaway_domain_store_acceptance` corpus
//! deliberately leaves to the builder: CRUD round-trips, entry-upsert
//! idempotency through the store API, the claim-lease lifecycle (contention
//! yields exactly one winner, expired leases reclaim, only the holder
//! completes or releases), atomic draw completion (a failed guard rolls the
//! insert back), the drawn-once announcement guard, raced draw inserts
//! leaving one row, and composite foreign keys binding entries and draws
//! to a live giveaway (missing parents fail, live children refuse a
//! parent delete, the child-first store delete still succeeds) on BOTH
//! chains: the cutover fixtures chain and the store chain the production
//! boot runner applies, so neither copy can silently lose the constraint.

use sqlx::types::time::OffsetDateTime;
use two_bot_core::giveaway::MemberStanding;
use two_bot_core::giveaway_store as store;
use two_bot_core::giveaway_store::{NewDraw, NewGiveaway};
use two_bot_testsupport::TestDatabase;

const GUILD: &str = "1545644954272137297";
const CHANNEL: &str = "200000000000000001";
const MESSAGE: &str = "200000000000000002";
const MOD: &str = "100000000000000099";
const NONCE: &str = "9f2c4a7e1b5d8f03a6c9e2b4d7f1a83c";
const SEED_0: &str = "fdab72cb4823dbf292f0ed3fea3abef20dc268169a90f6aea0a1cd4c1a8c15ab";
const SEED_1: &str = "16688231019cd5f768dcb0e2a604881b365c0ba7b242433b3e7ff96bde0bdf88";
const ELIGIBLE_HASH: &str = "deebe3bffe4ba1543bd568b42a31508a96ef5c0ba98464a3f1e572286ead0299";

fn at(seconds: i64) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(1_760_000_000 + seconds).expect("fixed test stamp")
}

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
                "CI must configure giveaway_store ({test})"
            );
            eprintln!("SKIP giveaway_store ({test}): TWO_TEST_DATABASE_URL not set");
            None
        }
    }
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

fn new_giveaway(id: &str, ends_at: OffsetDateTime) -> NewGiveaway {
    NewGiveaway {
        guild_id: GUILD.to_owned(),
        id: id.to_owned(),
        prize: "Two game keys".to_owned(),
        channel_id: CHANNEL.to_owned(),
        message_id: MESSAGE.to_owned(),
        created_by: MOD.to_owned(),
        winners_count: 2,
        ends_at,
        requirements_json: serde_json::json!({"roles": [], "min_account_age_days": 0}),
        max_entries: 500,
        draw_nonce: NONCE.to_owned(),
        created_at: at(0),
    }
}

fn new_draw(giveaway_id: &str, draw_no: i32, reroll_kind: Option<&str>, seed: &str) -> NewDraw {
    NewDraw {
        guild_id: GUILD.to_owned(),
        giveaway_id: giveaway_id.to_owned(),
        draw_no,
        drawn_at: at(3_700),
        eligible_count: 10,
        eligible_hash: ELIGIBLE_HASH.to_owned(),
        seed: seed.to_owned(),
        winner_ids: serde_json::json!(["100000000000000009", "100000000000000002"]),
        reroll_kind: reroll_kind.map(ToString::to_string),
    }
}

#[tokio::test]
async fn giveaway_delete_removes_definitions_entries_and_draws() -> Result<(), sqlx::Error> {
    let Some(fixture) = connect("giveaway_delete_removes_definitions_entries_and_draws").await
    else {
        return Ok(());
    };
    let pool = fixture.pool().clone();
    store::create_giveaway(&pool, &new_giveaway("gw01h455k", at(3_600))).await?;
    assert!(store::upsert_entry(&pool, GUILD, "gw01h455k", "100000000000000001", at(1)).await?);
    store::insert_draw(&pool, &new_draw("gw01h455k", 0, None, SEED_0)).await?;
    assert!(store::delete_giveaway(&pool, GUILD, "gw01h455k").await?);
    assert_eq!(store::get_giveaway(&pool, GUILD, "gw01h455k").await?, None);
    assert!(store::list_entries(&pool, GUILD, "gw01h455k")
        .await?
        .is_empty());
    assert!(store::get_draws(&pool, GUILD, "gw01h455k")
        .await?
        .is_empty());
    assert_eq!(
        store::latest_draw_no(&pool, GUILD, "gw01h455k").await?,
        None
    );
    assert!(!store::delete_giveaway(&pool, GUILD, "gw01h455k").await?);
    fixture.close().await.expect("drop test database");
    Ok(())
}

#[tokio::test]
async fn entry_upsert_collapses_repeats_and_keeps_first_stamp() -> Result<(), sqlx::Error> {
    let Some(fixture) = connect("entry_upsert_collapses_repeats_and_keeps_first_stamp").await
    else {
        return Ok(());
    };
    let pool = fixture.pool().clone();
    store::create_giveaway(&pool, &new_giveaway("gw01h455k", at(3_600))).await?;
    assert!(store::upsert_entry(&pool, GUILD, "gw01h455k", "100000000000000001", at(1)).await?);
    assert!(!store::upsert_entry(&pool, GUILD, "gw01h455k", "100000000000000001", at(2)).await?);
    assert!(store::upsert_entry(&pool, GUILD, "gw01h455k", "100000000000000002", at(3)).await?);
    let entries = store::list_entries(&pool, GUILD, "gw01h455k").await?;
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].user_id, "100000000000000001");
    assert_eq!(
        entries[0].entered_at,
        at(1),
        "the first click wins the stamp"
    );
    assert_eq!(entries[0].weight, 1);
    assert_eq!(entries[1].user_id, "100000000000000002");
    fixture.close().await.expect("drop test database");
    Ok(())
}

#[tokio::test]
async fn claim_due_holds_the_lease_until_reclaim() -> Result<(), sqlx::Error> {
    let Some(fixture) = connect("claim_due_holds_the_lease_until_reclaim").await else {
        return Ok(());
    };
    let pool = fixture.pool().clone();
    store::create_giveaway(&pool, &new_giveaway("gw01h455k", at(900))).await?;
    let claimed = store::claim_due_giveaway(&pool, GUILD, at(3_600), at(0), "lease-1")
        .await?
        .expect("due giveaway leases");
    assert_eq!(claimed.claim_token.as_deref(), Some("lease-1"));
    assert_eq!(
        store::claim_due_giveaway(&pool, GUILD, at(3_601), at(100), "lease-2")
            .await?
            .map(|row| row.id),
        None
    );
    sqlx::query("UPDATE giveaways SET claimed_at = $3 WHERE guild_id = $1 AND id = $2")
        .bind(GUILD)
        .bind("gw01h455k")
        .bind(at(50))
        .execute(&pool)
        .await?;
    let reclaimed = store::claim_due_giveaway(&pool, GUILD, at(3_602), at(3_602), "lease-3")
        .await?
        .expect("expired lease reclaims");
    assert_eq!(reclaimed.claim_token.as_deref(), Some("lease-3"));
    assert_eq!(reclaimed.claimed_at, Some(at(3_602)));
    fixture.close().await.expect("drop test database");
    Ok(())
}

#[tokio::test]
async fn claim_due_contention_leases_exactly_one_winner() -> Result<(), sqlx::Error> {
    let Some(fixture) = connect("claim_due_contention_leases_exactly_one_winner").await else {
        return Ok(());
    };
    let pool = fixture.pool().clone();
    let rival = fixture.independent_pool().await.expect("rival pool");
    store::create_giveaway(&pool, &new_giveaway("gw01h455k", at(900))).await?;
    let (left, right) = tokio::join!(
        store::claim_due_giveaway(&pool, GUILD, at(3_600), at(0), "lease-left"),
        store::claim_due_giveaway(&rival, GUILD, at(3_600), at(0), "lease-right")
    );
    let leases = [left?, right?];
    assert_eq!(
        leases.iter().filter(|lease| lease.is_some()).count(),
        1,
        "two tickers racing one due row lease exactly one winner"
    );
    let winner = leases.into_iter().flatten().next().expect("one winner");
    assert!(["lease-left", "lease-right"].contains(&winner.claim_token.as_deref().unwrap_or("")));
    fixture.close().await.expect("drop test database");
    Ok(())
}

#[tokio::test]
async fn release_claim_only_honors_the_holder() -> Result<(), sqlx::Error> {
    let Some(fixture) = connect("release_claim_only_honors_the_holder").await else {
        return Ok(());
    };
    let pool = fixture.pool().clone();
    store::create_giveaway(&pool, &new_giveaway("gw01h455k", at(900))).await?;
    store::claim_due_giveaway(&pool, GUILD, at(3_600), at(0), "lease-1")
        .await?
        .expect("due giveaway leases");
    assert!(!store::release_claim(&pool, GUILD, "gw01h455k", "lease-wrong", at(3_601)).await?);
    let held = store::get_giveaway(&pool, GUILD, "gw01h455k")
        .await?
        .expect("giveaway reads back");
    assert_eq!(held.claim_token.as_deref(), Some("lease-1"));
    assert!(store::release_claim(&pool, GUILD, "gw01h455k", "lease-1", at(3_601)).await?);
    let released = store::get_giveaway(&pool, GUILD, "gw01h455k")
        .await?
        .expect("giveaway reads back");
    assert_eq!(released.claim_token, None);
    assert_eq!(released.claimed_at, None);
    assert_eq!(released.updated_at, at(3_601));
    assert!(!store::release_claim(&pool, GUILD, "gw01h455k", "lease-1", at(3_602)).await?);
    fixture.close().await.expect("drop test database");
    Ok(())
}

#[tokio::test]
async fn complete_draw_rolls_back_when_the_guard_fails() -> Result<(), sqlx::Error> {
    let Some(fixture) = connect("complete_draw_rolls_back_when_the_guard_fails").await else {
        return Ok(());
    };
    let pool = fixture.pool().clone();
    store::create_giveaway(&pool, &new_giveaway("gw01h455k", at(900))).await?;
    store::claim_due_giveaway(&pool, GUILD, at(3_600), at(0), "lease-1")
        .await?
        .expect("due giveaway leases");
    assert_eq!(
        store::complete_draw(
            &pool,
            &new_draw("gw01h455k", 0, None, SEED_0),
            "lease-wrong",
            at(3_605)
        )
        .await?,
        None
    );
    assert!(store::get_draws(&pool, GUILD, "gw01h455k")
        .await?
        .is_empty());
    let open = store::get_giveaway(&pool, GUILD, "gw01h455k")
        .await?
        .expect("giveaway reads back");
    assert_eq!(open.status, "open");
    assert_eq!(open.claim_token.as_deref(), Some("lease-1"));
    assert!(
        store::set_giveaway_status(&pool, GUILD, "gw01h455k", "cancelled", at(3_606), "open")
            .await?
    );
    assert_eq!(
        store::complete_draw(
            &pool,
            &new_draw("gw01h455k", 0, None, SEED_0),
            "lease-1",
            at(3_607)
        )
        .await?,
        None
    );
    assert!(store::get_draws(&pool, GUILD, "gw01h455k")
        .await?
        .is_empty());
    assert!(
        store::set_giveaway_status(&pool, GUILD, "gw01h455k", "open", at(3_608), "cancelled")
            .await?
    );
    let row = store::complete_draw(
        &pool,
        &new_draw("gw01h455k", 0, None, SEED_0),
        "lease-1",
        at(3_609),
    )
    .await?
    .expect("holder completes");
    assert_eq!(row.draw_no, 0);
    assert_eq!(row.seed, SEED_0);
    assert_eq!(store::get_draws(&pool, GUILD, "gw01h455k").await?.len(), 1);
    let drawn = store::get_giveaway(&pool, GUILD, "gw01h455k")
        .await?
        .expect("giveaway reads back");
    assert_eq!(drawn.status, "drawn");
    assert_eq!(drawn.claim_token, None);
    assert_eq!(drawn.updated_at, at(3_609));
    fixture.close().await.expect("drop test database");
    Ok(())
}

#[tokio::test]
async fn raced_draw_inserts_leave_one_row() -> Result<(), sqlx::Error> {
    let Some(fixture) = connect("raced_draw_inserts_leave_one_row").await else {
        return Ok(());
    };
    let pool = fixture.pool().clone();
    let rival = fixture.independent_pool().await.expect("rival pool");
    store::create_giveaway(&pool, &new_giveaway("gw01h455k", at(900))).await?;
    let left_draw = new_draw("gw01h455k", 0, None, SEED_0);
    let right_draw = new_draw("gw01h455k", 0, None, SEED_0);
    let (left, right) = tokio::join!(
        store::insert_draw(&pool, &left_draw),
        store::insert_draw(&rival, &right_draw)
    );
    let mut outcomes = [left, right];
    outcomes.sort_by_key(|outcome| outcome.is_err());
    assert!(outcomes[0].is_ok(), "one racer wins the round");
    assert_sqlstate(outcomes[1].as_ref().expect_err("one racer loses"), "23505");
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM giveaway_draws WHERE guild_id = $1 AND giveaway_id = $2",
    )
    .bind(GUILD)
    .bind("gw01h455k")
    .fetch_one(&pool)
    .await?;
    assert_eq!(count, 1, "the same round draws exactly once");
    fixture.close().await.expect("drop test database");
    Ok(())
}

#[tokio::test]
async fn child_rows_stay_bound_to_their_giveaway() -> Result<(), sqlx::Error> {
    let Some(fixture) = connect("child_rows_stay_bound_to_their_giveaway").await else {
        return Ok(());
    };
    let pool = fixture.pool().clone();
    let missing_entry =
        store::upsert_entry(&pool, GUILD, "gw-missing", "100000000000000001", at(1))
            .await
            .expect_err("entry without a giveaway must fail");
    assert_sqlstate(&missing_entry, "23503");
    let missing_draw = store::insert_draw(&pool, &new_draw("gw-missing", 0, None, SEED_0))
        .await
        .expect_err("draw without a giveaway must fail");
    assert_sqlstate(&missing_draw, "23503");
    store::create_giveaway(&pool, &new_giveaway("gw01h455k", at(900))).await?;
    assert!(store::upsert_entry(&pool, GUILD, "gw01h455k", "100000000000000001", at(1)).await?);
    store::insert_draw(&pool, &new_draw("gw01h455k", 0, None, SEED_0)).await?;
    let refused = sqlx::query("DELETE FROM giveaways WHERE guild_id = $1 AND id = $2")
        .bind(GUILD)
        .bind("gw01h455k")
        .execute(&pool)
        .await
        .expect_err("parent delete with live children must fail");
    assert_sqlstate(&refused, "23503");
    assert!(store::delete_giveaway(&pool, GUILD, "gw01h455k").await?);
    let entries: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM giveaway_entries WHERE guild_id = $1 AND giveaway_id = $2",
    )
    .bind(GUILD)
    .bind("gw01h455k")
    .fetch_one(&pool)
    .await?;
    let draws: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM giveaway_draws WHERE guild_id = $1 AND giveaway_id = $2",
    )
    .bind(GUILD)
    .bind("gw01h455k")
    .fetch_one(&pool)
    .await?;
    assert_eq!((entries, draws), (0, 0), "explicit delete removes all rows");
    fixture.close().await.expect("drop test database");
    Ok(())
}

#[tokio::test]
async fn resumed_giveaway_takes_entries_until_its_new_end() -> Result<(), sqlx::Error> {
    let Some(fixture) = connect("resumed_giveaway_takes_entries_until_its_new_end").await else {
        return Ok(());
    };
    let pool = fixture.pool().clone();
    let staff = fixture.independent_pool().await.expect("second client");
    let resumptions = || {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM automation_audit_log WHERE action = 'giveaway.resume'",
        )
        .fetch_one(&pool)
    };

    store::create_giveaway(&pool, &new_giveaway("gw_ending", at(3_600))).await?;
    assert!(store::pause_giveaway(&pool, GUILD, "gw_ending", at(100)).await?);
    let claimed =
        store::claim_specific(&pool, GUILD, "gw_ending", at(200), at(0), "stopped").await?;
    assert!(claimed.is_some());
    for now in [300, 800] {
        let refused = store::resume_giveaway(&staff, GUILD, "gw_ending", at(now)).await?;
        assert_eq!(refused, None, "a claim refuses the resume at {now}");
        assert_eq!(
            store::get_giveaway(&pool, GUILD, "gw_ending").await?,
            claimed
        );
        assert_eq!(resumptions().await?, 0, "a refusal is not audited as done");
    }
    assert!(
        store::claim_specific(&pool, GUILD, "gw_ending", at(800), at(200), "next")
            .await?
            .is_some(),
        "staff can end it again"
    );
    let draw = new_draw("gw_ending", 0, None, SEED_0);
    assert!(
        store::commit_draw_from(&pool, &draw, "next", at(800), "paused")
            .await?
            .is_some()
    );
    let again = store::claim_specific(&pool, GUILD, "gw_ending", at(1_400), at(800), "again");
    assert_eq!(again.await?, None, "a drawn giveaway does not end twice");
    assert_eq!(store::get_draws(&pool, GUILD, "gw_ending").await?.len(), 1);

    store::create_giveaway(&pool, &new_giveaway("gw_resumed", at(3_600))).await?;
    assert!(store::pause_giveaway(&pool, GUILD, "gw_resumed", at(100)).await?);
    assert!(
        store::claim_specific(&pool, GUILD, "gw_resumed", at(200), at(0), "failed")
            .await?
            .is_some()
    );
    assert!(store::release_claim(&pool, GUILD, "gw_resumed", "failed", at(201)).await?);
    let resumed = store::resume_giveaway(&staff, GUILD, "gw_resumed", at(300)).await?;
    assert_eq!(resumed, Some(at(3_800)));
    assert_eq!(resumptions().await?, 1);
    let standing = MemberStanding {
        role_ids: Vec::new(),
        account_age_days: 0,
        guild_age_days: 0,
    };
    assert_eq!(
        store::admit_entry(&pool, GUILD, "gw_resumed", MOD, &standing, at(3_799)).await?,
        store::EntryAdmission::Entered
    );
    let early = store::claim_due_giveaway(&pool, GUILD, at(3_799), at(3_199), "early").await?;
    assert_eq!(early, None);
    let due = store::claim_due_giveaway(&pool, GUILD, at(3_800), at(3_200), "due").await?;
    assert_eq!(due.map(|row| row.id).as_deref(), Some("gw_resumed"));
    staff.close().await;
    fixture.close().await.expect("drop test database");
    Ok(())
}

#[tokio::test]
async fn pause_resume_extend_move_the_lifecycle() -> Result<(), sqlx::Error> {
    let Some(fixture) = connect("pause_resume_extend_move_the_lifecycle").await else {
        return Ok(());
    };
    let pool = fixture.pool().clone();
    store::create_giveaway(&pool, &new_giveaway("gw_pause_01", at(3_600))).await?;
    assert!(store::pause_giveaway(&pool, GUILD, "gw_pause_01", at(100)).await?);
    assert!(
        !store::pause_giveaway(&pool, GUILD, "gw_pause_01", at(101)).await?,
        "a paused row does not pause twice"
    );
    assert!(
        !store::pause_giveaway(&pool, GUILD, "gw_pause_missing", at(101)).await?,
        "an unknown id does not pause"
    );
    let paused = store::get_giveaway(&pool, GUILD, "gw_pause_01")
        .await?
        .expect("paused row");
    assert_eq!(paused.status, "paused");
    assert_eq!(paused.paused_at, Some(at(100)));
    let resumed = store::resume_giveaway(&pool, GUILD, "gw_pause_01", at(100 + 1_800))
        .await?
        .expect("resume extends the deadline");
    assert_eq!(
        resumed.unix_timestamp(),
        at(3_600 + 1_800).unix_timestamp(),
        "resume adds the paused span to the deadline"
    );
    let reopened = store::get_giveaway(&pool, GUILD, "gw_pause_01")
        .await?
        .expect("resumed row");
    assert_eq!(reopened.status, "open");
    assert_eq!(reopened.paused_at, None);
    assert!(
        store::resume_giveaway(&pool, GUILD, "gw_pause_01", at(2_000))
            .await?
            .is_none(),
        "an open row does not resume"
    );
    let extended = store::extend_giveaway(&pool, GUILD, "gw_pause_01", 600, at(2_000))
        .await?
        .expect("extend adds seconds");
    assert_eq!(
        extended.unix_timestamp(),
        at(3_600 + 1_800 + 600).unix_timestamp()
    );
    assert!(
        store::extend_giveaway(&pool, GUILD, "gw_pause_01", 0, at(2_001))
            .await?
            .is_none(),
        "an out-of-bounds extension changes nothing"
    );
    assert!(
        store::cancel_audited(&pool, GUILD, "gw_pause_01", MOD)
            .await?
            .is_some(),
        "cancel the control row"
    );
    assert!(
        store::extend_giveaway(&pool, GUILD, "gw_pause_01", 600, at(2_002))
            .await?
            .is_none(),
        "a cancelled row does not extend"
    );
    fixture.close().await.expect("drop test database");
    Ok(())
}

#[tokio::test]
async fn extended_giveaway_is_not_drawn_before_its_new_end() -> Result<(), sqlx::Error> {
    let Some(fixture) = connect("extended_giveaway_is_not_drawn_before_its_new_end").await else {
        return Ok(());
    };
    let pool = fixture.pool().clone();
    let claim_due = |now: i64, token: &'static str| {
        let pool = pool.clone();
        async move {
            store::claim_due_giveaway(&pool, GUILD, at(now), at(now - 600), token)
                .await
                .map(|row| row.map(|row| row.id))
        }
    };
    let extensions = || {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM automation_audit_log WHERE action = 'giveaway.extend'",
        )
        .fetch_one(&pool)
    };

    let drawn = Some("gw_drawn".to_owned());
    store::create_giveaway(&pool, &new_giveaway("gw_drawn", at(3_600))).await?;
    assert_eq!(claim_due(3_600, "stopped").await?, drawn);
    let claimed = store::get_giveaway(&pool, GUILD, "gw_drawn").await?;
    let refused = store::extend_giveaway(&pool, GUILD, "gw_drawn", 3_600, at(3_601)).await?;
    assert_eq!(refused, None, "a claimed draw refuses the extension");
    assert_eq!(
        store::get_giveaway(&pool, GUILD, "gw_drawn").await?,
        claimed
    );
    assert_eq!(extensions().await?, 0, "a refusal is not audited as done");
    assert_eq!(claim_due(4_200, "next").await?, drawn, "the draw recovers");
    let draw = new_draw("gw_drawn", 0, None, SEED_0);
    assert!(
        store::commit_draw_from(&pool, &draw, "next", at(4_200), "open")
            .await?
            .is_some()
    );
    let owed = store::list_owed_announcements(&pool, GUILD, at(4_200), 25).await?;
    assert_eq!(owed.len(), 1, "its winners are still announced");

    let open = Some("gw_open".to_owned());
    store::create_giveaway(&pool, &new_giveaway("gw_open", at(3_600))).await?;
    for (end, member) in [(4_200, "100000000000000001"), (4_800, "100000000000000002")] {
        let extended = store::extend_giveaway(&pool, GUILD, "gw_open", 600, at(end - 599)).await?;
        assert_eq!(extended, Some(at(end)));
        assert_eq!(claim_due(end - 1, "early").await?, None);
        let standing = MemberStanding {
            role_ids: Vec::new(),
            account_age_days: 0,
            guild_age_days: 0,
        };
        assert_eq!(
            store::admit_entry(&pool, GUILD, "gw_open", member, &standing, at(end - 1)).await?,
            store::EntryAdmission::Entered
        );
        assert_eq!(claim_due(end, "failed").await?, open);
        assert!(store::release_claim(&pool, GUILD, "gw_open", "failed", at(end)).await?);
    }
    assert_eq!(extensions().await?, 2);
    fixture.close().await.expect("drop test database");
    Ok(())
}

/// A dropped transaction keeps its locks until the pool takes the connection back. The
/// `stuck` pool never does, so a refusal frees the row only by rolling back itself.
#[tokio::test]
async fn a_refusal_unlocks_the_giveaway_before_it_returns() -> Result<(), sqlx::Error> {
    let Some(fixture) = connect("a_refusal_unlocks_the_giveaway_before_it_returns").await else {
        return Ok(());
    };
    let pool = fixture.pool().clone();
    let stuck = sqlx::postgres::PgPoolOptions::new()
        .max_connections(20)
        .after_release(|_, _| Box::pin(std::future::pending()))
        .connect_lazy_with(pool.connect_options().as_ref().clone());
    let last_second = OffsetDateTime::from_unix_timestamp(253_402_300_799).expect("year 9999");

    for (id, ends_at, seconds) in [
        ("extend_claimed", at(3_600), 600),
        ("extend_by_nothing", at(3_600), 0),
        ("extend_past_9999", last_second, 600),
    ] {
        store::create_giveaway(&pool, &new_giveaway(id, ends_at)).await?;
        if id == "extend_claimed" {
            let claim = store::claim_specific(&pool, GUILD, id, at(100), at(0), "draw").await?;
            assert!(claim.is_some());
        }
        let refused = store::extend_giveaway(&stuck, GUILD, id, seconds, at(200)).await?;
        assert_eq!(refused, None, "{id}");
    }

    for (id, ends_at) in [
        ("resume_open", at(3_600)),
        ("resume_claimed", at(3_600)),
        ("resume_past_9999", last_second),
    ] {
        store::create_giveaway(&pool, &new_giveaway(id, ends_at)).await?;
        if id != "resume_open" {
            assert!(store::pause_giveaway(&pool, GUILD, id, at(100)).await?);
        }
        if id == "resume_claimed" {
            let claim = store::claim_specific(&pool, GUILD, id, at(100), at(0), "draw").await?;
            assert!(claim.is_some());
        }
        let refused = store::resume_giveaway(&stuck, GUILD, id, at(200)).await?;
        assert_eq!(refused, None, "{id}");
    }

    let standing = MemberStanding {
        role_ids: Vec::new(),
        account_age_days: 0,
        guild_age_days: 0,
    };
    let busy = "100000000000000010";
    for n in 0..10 {
        let id = format!("other_{n}");
        store::create_giveaway(&pool, &new_giveaway(&id, at(3_600))).await?;
        assert!(store::upsert_entry(&pool, GUILD, &id, busy, at(200)).await?);
    }
    for (id, member, expected) in [
        ("enter_ended", MOD, store::EntryAdmission::Closed),
        ("enter_bad_role", MOD, store::EntryAdmission::Ineligible),
        ("enter_too_new", MOD, store::EntryAdmission::Ineligible),
        ("enter_twice", MOD, store::EntryAdmission::AlreadyEntered),
        ("enter_busy", busy, store::EntryAdmission::RateLimited),
        ("enter_full", MOD, store::EntryAdmission::Full),
    ] {
        let mut giveaway = new_giveaway(id, at(3_600));
        match id {
            "enter_ended" => giveaway.ends_at = at(200),
            "enter_bad_role" => giveaway.requirements_json = serde_json::json!({"roles": ["0"]}),
            "enter_too_new" => {
                giveaway.requirements_json = serde_json::json!({"min_account_age_days": 1});
            }
            "enter_full" => giveaway.max_entries = 2,
            _ => {}
        }
        store::create_giveaway(&pool, &giveaway).await?;
        let entered: &[&str] = match id {
            "enter_twice" => &[MOD],
            "enter_full" => &["100000000000000001", "100000000000000002"],
            _ => &[],
        };
        for entrant in entered {
            assert!(store::upsert_entry(&pool, GUILD, id, entrant, at(1)).await?);
        }
        let refused = store::admit_entry(&stuck, GUILD, id, member, &standing, at(200)).await?;
        assert_eq!(refused, expected, "{id}");
    }

    let locked: Vec<String> = sqlx::query_scalar(
        "WITH free AS (SELECT id FROM giveaways FOR UPDATE SKIP LOCKED)
         SELECT id FROM giveaways WHERE id NOT IN (SELECT id FROM free) ORDER BY id",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(locked, Vec::<String>::new(), "refused but still locked");
    fixture.close().await.expect("drop test database");
    Ok(())
}

#[tokio::test]
async fn unannounced_sweep_lists_drawn_until_marked() -> Result<(), sqlx::Error> {
    let Some(fixture) = connect("unannounced_sweep_lists_drawn_until_marked").await else {
        return Ok(());
    };
    let pool = fixture.pool().clone();
    store::create_giveaway(&pool, &new_giveaway("gw_sweep_01", at(3_600))).await?;
    assert!(
        store::claim_specific(&pool, GUILD, "gw_sweep_01", at(100), at(0), "claim-sweep")
            .await?
            .is_some()
    );
    assert!(store::complete_draw(
        &pool,
        &new_draw("gw_sweep_01", 0, None, SEED_0),
        "claim-sweep",
        at(101)
    )
    .await?
    .is_some());
    let pending = store::list_unannounced(&pool, GUILD, 25).await?;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, "gw_sweep_01");
    assert!(store::mark_announced(&pool, GUILD, "gw_sweep_01", at(102)).await?);
    assert!(
        store::list_unannounced(&pool, GUILD, 25).await?.is_empty(),
        "a marked row leaves the sweep"
    );
    assert!(store::unmark_announced(&pool, GUILD, "gw_sweep_01", at(103)).await?);
    assert_eq!(
        store::list_unannounced(&pool, GUILD, 25).await?.len(),
        1,
        "reopening the marker rejoins the sweep"
    );
    assert!(
        !store::unmark_announced(&pool, GUILD, "gw_sweep_missing", at(104)).await?,
        "an unknown id does not reopen"
    );
    fixture.close().await.expect("drop test database");
    Ok(())
}

#[tokio::test]
async fn insert_reroll_draw_reopens_the_unannounced_marker_atomically() -> Result<(), sqlx::Error> {
    let Some(fixture) =
        connect("insert_reroll_draw_reopens_the_unannounced_marker_atomically").await
    else {
        return Ok(());
    };
    let pool = fixture.pool().clone();
    store::create_giveaway(&pool, &new_giveaway("gw_reroll_reopen_01", at(3_600))).await?;
    for member in ["100000000000000009", "100000000000000002"] {
        store::upsert_entry(&pool, GUILD, "gw_reroll_reopen_01", member, at(1)).await?;
    }
    assert!(store::claim_specific(
        &pool,
        GUILD,
        "gw_reroll_reopen_01",
        at(100),
        at(0),
        "claim-reopen"
    )
    .await?
    .is_some());
    assert!(store::complete_draw(
        &pool,
        &new_draw("gw_reroll_reopen_01", 0, None, SEED_0),
        "claim-reopen",
        at(101)
    )
    .await?
    .is_some());
    assert!(store::mark_announced(&pool, GUILD, "gw_reroll_reopen_01", at(102)).await?);
    assert!(
        store::list_unannounced(&pool, GUILD, 25).await?.is_empty(),
        "a marked row leaves the sweep"
    );
    let reroll = store::insert_reroll_draw(
        &pool,
        &new_draw("gw_reroll_reopen_01", 1, Some("full"), SEED_1),
    )
    .await?;
    assert_eq!(reroll.draw_no, 1);
    let pending = store::list_unannounced(&pool, GUILD, 25).await?;
    assert_eq!(
        pending.len(),
        1,
        "the reroll round rejoins the sweep before any announce runs, \
         so a crash after the insert can never lose it behind round 0's stamp"
    );
    assert_eq!(pending[0].id, "gw_reroll_reopen_01");
    let draws = store::get_draws(&pool, GUILD, "gw_reroll_reopen_01").await?;
    assert_eq!(draws.len(), 2, "reroll appends; the first row is intact");
    assert_eq!(draws[0].draw_no, 0);
    fixture.close().await.expect("drop test database");
    Ok(())
}

#[tokio::test]
async fn draw_and_reroll_audits_carry_round_ids_idempotently() -> Result<(), sqlx::Error> {
    let Some(fixture) = connect("draw_and_reroll_audits_carry_round_ids_idempotently").await else {
        return Ok(());
    };
    let pool = fixture.pool().clone();
    store::create_giveaway(&pool, &new_giveaway("gw_audit_01", at(3_600))).await?;
    store::audit_draw(&pool, GUILD, "gw_audit_01", 0, None, at(100)).await?;
    store::audit_reroll(&pool, GUILD, "gw_audit_01", 1, Some(MOD), at(200)).await?;
    store::audit_draw(&pool, GUILD, "gw_audit_01", 0, None, at(101)).await?;
    let audits: Vec<(String, Option<String>, String)> = sqlx::query_as(
        "SELECT action::text, target_key::text, outcome::text FROM automation_audit_log \
         WHERE guild_id = $1 AND action IN ('giveaway.draw', 'giveaway.reroll') ORDER BY id",
    )
    .bind(GUILD)
    .fetch_all(&pool)
    .await?;
    assert_eq!(audits.len(), 2, "the rewrite is a no-op, not a duplicate");
    assert_eq!(
        audits[0],
        (
            "giveaway.draw".to_owned(),
            Some("gw_audit_01".to_owned()),
            "ok".to_owned()
        )
    );
    assert_eq!(audits[1].0, "giveaway.reroll");
    assert_eq!(audits[1].1.as_deref(), Some("gw_audit_01"));
    assert!(
        !format!("{audits:?}").contains("Two game keys"),
        "audit rows carry ids, never prize text"
    );
    fixture.close().await.expect("drop test database");
    Ok(())
}

/// Any number of workers may ask at once. One gets the channel, and nobody gets it again
/// for ten seconds. Other channels do not wait.
#[tokio::test]
async fn one_worker_searches_a_channel_in_ten_seconds() -> Result<(), sqlx::Error> {
    let Some(fixture) = connect("one_worker_searches_a_channel_in_ten_seconds").await else {
        return Ok(());
    };
    let pool = fixture.pool().clone();
    let ask = |channel| store::claim_history(&pool, GUILD, channel);
    let pass = |seconds: i64| {
        sqlx::query(
            "UPDATE automation_audit_log SET created_at = created_at - $1 * interval '1 second'",
        )
        .bind(seconds)
        .execute(&pool)
    };
    for round in 1..=3 {
        let (a, b, c) = tokio::try_join!(ask(CHANNEL), ask(CHANNEL), ask(CHANNEL))?;
        assert_eq!([a, b, c].iter().filter(|yes| **yes).count(), 1, "{round}");
        pass(9).await?;
        assert!(!ask(CHANNEL).await?, "{round}: too early");
        pass(1).await?;
    }
    assert!(ask(CHANNEL).await?);
    assert!(ask(MESSAGE).await?, "another channel");
    assert!(!ask(MESSAGE).await?);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM automation_audit_log")
        .fetch_one(&pool)
        .await?;
    assert_eq!(rows, 2, "one row per channel");
    fixture.close().await.expect("drop test database");
    Ok(())
}
