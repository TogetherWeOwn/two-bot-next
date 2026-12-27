#![cfg(feature = "db")]

use sqlx::types::time::OffsetDateTime;
use sqlx::PgPool;
use time::Duration;
use two_bot_core::giveaway::{draw_seed, eligible_hash, MemberStanding};
use two_bot_core::giveaway_store::{
    self as store, EntryAdmission, GiveawayRow, NewDraw, NewGiveaway,
};
use two_bot_testsupport::TestDatabase;

const GIVEAWAY_ID: &str = "gw_extend_claim";
const CHANNEL: &str = "200000000000000001";
const MESSAGE: &str = "200000000000000002";
const CREATOR: &str = "100000000000000098";
const STAFF: &str = "100000000000000099";
const NONCE: &str = "9f2c4a7e1b5d8f03a6c9e2b4d7f1a83c";
const CLAIM_LEASE_SECS: i64 = 600;
const EXTEND_SECS: i64 = 3_600;

#[derive(Clone, Copy, Debug)]
enum StartMode {
    OpenDue,
    OpenBeforeDeadline,
    Paused,
}

impl StartMode {
    fn status(self) -> &'static str {
        match self {
            Self::OpenDue | Self::OpenBeforeDeadline => "open",
            Self::Paused => "paused",
        }
    }

    fn initial_ends_at_secs(self) -> i64 {
        match self {
            Self::OpenDue | Self::Paused => 3_600,
            Self::OpenBeforeDeadline => 7_200,
        }
    }

    fn uses_due_claim(self) -> bool {
        matches!(self, Self::OpenDue)
    }

    fn guild_prefix(self) -> &'static str {
        match self {
            Self::OpenDue => "15503637010000",
            Self::OpenBeforeDeadline => "15503637020000",
            Self::Paused => "15503637030000",
        }
    }

    fn token_prefix(self) -> &'static str {
        match self {
            Self::OpenDue => "due",
            Self::OpenBeforeDeadline => "early-end",
            Self::Paused => "paused-end",
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum ModelOp {
    Claim,
    ExpireAbandonedClaim,
    ReleaseClaim,
    Extend,
    CommitDraw,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ExtendAuditFact {
    id: String,
    actor_id: Option<String>,
    action: String,
    outcome: String,
    xmin: String,
}

fn at(seconds: i64) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(1_760_000_000 + seconds).expect("fixed test timestamp")
}

async fn connect(test: &str) -> Option<TestDatabase> {
    match std::env::var("TWO_TEST_DATABASE_URL") {
        Ok(url) => Some(
            TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
                .await
                .expect("create migrated disposable test database"),
        ),
        Err(_) => {
            assert_ne!(
                std::env::var("GITHUB_ACTIONS").as_deref(),
                Ok("true"),
                "CI must configure giveaway_extend_claim_model ({test})"
            );
            eprintln!("SKIP giveaway_extend_claim_model ({test}): TWO_TEST_DATABASE_URL not set");
            None
        }
    }
}

fn new_giveaway(guild_id: &str, id: &str, ends_at: OffsetDateTime) -> NewGiveaway {
    NewGiveaway {
        guild_id: guild_id.to_owned(),
        id: id.to_owned(),
        prize: "Two game keys".to_owned(),
        channel_id: CHANNEL.to_owned(),
        message_id: MESSAGE.to_owned(),
        created_by: CREATOR.to_owned(),
        winners_count: 1,
        ends_at,
        requirements_json: serde_json::json!({"roles": [], "min_account_age_days": 0}),
        max_entries: 500,
        draw_nonce: NONCE.to_owned(),
        created_at: at(0),
    }
}

fn new_draw(guild_id: &str, giveaway_id: &str, drawn_at: OffsetDateTime) -> NewDraw {
    NewDraw {
        guild_id: guild_id.to_owned(),
        giveaway_id: giveaway_id.to_owned(),
        draw_no: 0,
        drawn_at,
        eligible_count: 0,
        eligible_hash: eligible_hash(&[]),
        seed: draw_seed(NONCE, 0).expect("valid seed"),
        winner_ids: serde_json::json!([]),
        reroll_kind: None,
    }
}

fn assert_refused_repeat_draw(
    result: Result<Option<store::GiveawayDrawRow>, sqlx::Error>,
    context: &str,
) {
    match result {
        Ok(None) => {}
        Ok(Some(row)) => panic!("{context}: already-drawn round committed again: {row:?}"),
        Err(error) => {
            assert_eq!(
                error
                    .as_database_error()
                    .expect("database error")
                    .code()
                    .as_deref(),
                Some("23505"),
                "{context}: unexpected error on repeat draw: {error}"
            );
        }
    }
}

fn plain_standing() -> MemberStanding {
    MemberStanding {
        role_ids: Vec::new(),
        account_age_days: 0,
        guild_age_days: 0,
    }
}

async fn giveaway_row(pool: &PgPool, guild_id: &str, id: &str) -> GiveawayRow {
    store::get_giveaway(pool, guild_id, id)
        .await
        .expect("read giveaway row")
        .expect("seeded giveaway exists")
}

async fn assert_persisted_claim(
    pool: &PgPool,
    guild_id: &str,
    returned: &GiveawayRow,
    expected_token: &str,
    expected_claimed_at: OffsetDateTime,
    context: &str,
) -> GiveawayRow {
    assert_eq!(
        returned.claim_token.as_deref(),
        Some(expected_token),
        "{context}: returned claim_token mismatch"
    );
    assert_eq!(
        returned.claimed_at,
        Some(expected_claimed_at),
        "{context}: returned claimed_at mismatch"
    );
    let persisted = giveaway_row(pool, guild_id, GIVEAWAY_ID).await;
    assert_eq!(
        persisted.claim_token.as_deref(),
        Some(expected_token),
        "{context}: persisted claim_token mismatch"
    );
    assert_eq!(
        persisted.claimed_at,
        Some(expected_claimed_at),
        "{context}: persisted claimed_at mismatch"
    );
    persisted
}

async fn row_xmin(pool: &PgPool, guild_id: &str, id: &str) -> String {
    sqlx::query_scalar("SELECT xmin::text FROM giveaways WHERE guild_id = $1 AND id = $2")
        .bind(guild_id)
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("read giveaway xmin")
}

async fn wait_for_row_lock_release(
    pool: &PgPool,
    guild_id: &str,
    id: &str,
) -> Result<(), sqlx::Error> {
    let locked: Option<i32> =
        sqlx::query_scalar("SELECT 1 FROM giveaways WHERE guild_id = $1 AND id = $2 FOR UPDATE")
            .bind(guild_id)
            .bind(id)
            .fetch_optional(pool)
            .await?;
    assert_eq!(
        locked,
        Some(1),
        "target giveaway row must exist while waiting for lock release"
    );
    Ok(())
}

async fn extend_audits(pool: &PgPool, guild_id: &str, id: &str) -> Vec<ExtendAuditFact> {
    let rows: Vec<(String, Option<String>, String, String, String)> = sqlx::query_as(
        "SELECT id::text, actor_id::text, action::text, outcome::text, xmin::text
           FROM automation_audit_log
          WHERE guild_id = $1 AND target_key = $2 AND action = 'giveaway.extend'
          ORDER BY created_at, id",
    )
    .bind(guild_id)
    .bind(id)
    .fetch_all(pool)
    .await
    .expect("read giveaway.extend audits");
    rows.into_iter()
        .map(|(id, actor_id, action, outcome, xmin)| ExtendAuditFact {
            id,
            actor_id,
            action,
            outcome,
            xmin,
        })
        .collect()
}

fn all_sequences<T: Copy>(ops: &[T], depth: usize) -> Vec<Vec<T>> {
    let mut sequences = vec![Vec::new()];
    for _ in 0..depth {
        let mut next = Vec::with_capacity(sequences.len() * ops.len());
        for prefix in &sequences {
            for &op in ops {
                let mut extended = prefix.clone();
                extended.push(op);
                next.push(extended);
            }
        }
        sequences = next;
    }
    sequences
}

async fn assert_extend_step(
    pool: &PgPool,
    guild_id: &str,
    id: &str,
    now_secs: i64,
    step: usize,
    trace: &str,
    promised_end: &mut Option<OffsetDateTime>,
) -> Result<(), sqlx::Error> {
    let before = giveaway_row(pool, guild_id, id).await;
    let before_xmin = row_xmin(pool, guild_id, id).await;
    let before_audits = extend_audits(pool, guild_id, id).await;
    let extended =
        store::extend_audited(pool, guild_id, id, EXTEND_SECS, Some(STAFF), at(now_secs)).await?;
    let after = giveaway_row(pool, guild_id, id).await;
    let after_xmin = row_xmin(pool, guild_id, id).await;
    let after_audits = extend_audits(pool, guild_id, id).await;

    let may_extend =
        matches!(before.status.as_str(), "open" | "paused") && before.claim_token.is_none();
    if !may_extend {
        assert_eq!(
            extended,
            None,
            "{trace}: step {step} must refuse extend when status={} claim_token_present={}",
            before.status,
            before.claim_token.is_some()
        );
        assert_eq!(
            after, before,
            "{trace}: refused extend mutated giveaway row"
        );
        assert_eq!(
            after_xmin, before_xmin,
            "{trace}: refused extend committed a row update"
        );
        assert_eq!(
            after_audits, before_audits,
            "{trace}: refused extend wrote a success audit row"
        );
        if before.status == "open" && before.claim_token.is_some() {
            let member = format!("1000000000000001{:02}", step + 1);
            assert_eq!(
                store::admit_entry(pool, guild_id, id, &member, &plain_standing(), at(now_secs))
                    .await?,
                EntryAdmission::Closed,
                "{trace}: claimed giveaway must stay closed to entries"
            );
        }
        wait_for_row_lock_release(pool, guild_id, id).await?;
        return Ok(());
    }

    let expected_end = before.ends_at + Duration::seconds(EXTEND_SECS);
    assert_eq!(
        extended,
        Some(expected_end),
        "{trace}: unclaimed {} giveaway must extend",
        before.status
    );
    assert_eq!(after.ends_at, expected_end, "{trace}: stored new deadline");
    assert_eq!(after.status, before.status, "{trace}: status preserved");
    assert_eq!(
        after.paused_at, before.paused_at,
        "{trace}: paused_at preserved"
    );
    assert_eq!(after.claim_token, None, "{trace}: extended row unclaimed");
    assert_ne!(
        after_xmin, before_xmin,
        "{trace}: accepted extend commits a transaction"
    );
    assert_eq!(
        after_audits.len(),
        before_audits.len() + 1,
        "{trace}: accepted extend appends one audit row"
    );
    let added: Vec<&ExtendAuditFact> = after_audits
        .iter()
        .filter(|fact| !before_audits.iter().any(|prior| prior.id == fact.id))
        .collect();
    assert_eq!(added.len(), 1, "{trace}: exactly one new audit row");
    assert_eq!(added[0].actor_id.as_deref(), Some(STAFF));
    assert_eq!(added[0].action, "giveaway.extend");
    assert_eq!(added[0].outcome, "ok");
    assert_eq!(
        added[0].xmin, after_xmin,
        "{trace}: extend mutation and audit must commit in one transaction"
    );
    *promised_end = Some(expected_end);
    if after.status == "open" && expected_end > at(now_secs) {
        let member = format!("1000000000000002{:02}", step + 1);
        assert_eq!(
            store::admit_entry(pool, guild_id, id, &member, &plain_standing(), at(now_secs))
                .await?,
            EntryAdmission::Entered,
            "{trace}: accepted open extend must keep entries open"
        );
        assert_eq!(
            store::claim_due_giveaway(
                pool,
                guild_id,
                at(now_secs),
                at(now_secs - CLAIM_LEASE_SECS),
                "early-due-probe",
            )
            .await?,
            None,
            "{trace}: accepted open extend must block due claims before the new end"
        );
    }
    Ok(())
}

async fn run_model_check(pool: &PgPool, mode: StartMode) -> Result<(), sqlx::Error> {
    let ops = [
        ModelOp::Claim,
        ModelOp::ExpireAbandonedClaim,
        ModelOp::ReleaseClaim,
        ModelOp::Extend,
        ModelOp::CommitDraw,
    ];
    let sequences = all_sequences(&ops, 4);
    assert_eq!(sequences.len(), 625);

    for (seq_idx, sequence) in sequences.iter().enumerate() {
        let guild_id = format!("{}{seq_idx:04}", mode.guild_prefix());
        let trace = format!("{mode:?}[{seq_idx}] {sequence:?}");
        store::create_giveaway(
            pool,
            &new_giveaway(&guild_id, GIVEAWAY_ID, at(mode.initial_ends_at_secs())),
        )
        .await?;
        if matches!(mode, StartMode::Paused) {
            assert!(
                store::pause_audited(pool, &guild_id, GIVEAWAY_ID, Some(STAFF), at(100)).await?,
                "{trace}: seed paused row"
            );
        }

        let mut now_secs = 3_600;
        let mut promised_end: Option<OffsetDateTime> = None;
        let mut issued_tokens: Vec<String> = Vec::new();
        let mut active_claimed_at: Option<OffsetDateTime> = None;

        for (step, op) in sequence.iter().enumerate() {
            match op {
                ModelOp::Claim => {
                    let before = giveaway_row(pool, &guild_id, GIVEAWAY_ID).await;
                    let token = format!("{}-{seq_idx}-{step}", mode.token_prefix());
                    let claim_time = at(now_secs);
                    let reclaim_before = at(now_secs - CLAIM_LEASE_SECS);
                    let claimed = if mode.uses_due_claim() {
                        store::claim_due_giveaway(
                            pool,
                            &guild_id,
                            claim_time,
                            reclaim_before,
                            &token,
                        )
                        .await?
                    } else {
                        store::claim_specific(
                            pool,
                            &guild_id,
                            GIVEAWAY_ID,
                            claim_time,
                            reclaim_before,
                            &token,
                        )
                        .await?
                    };
                    let lease_available =
                        active_claimed_at.is_none_or(|claimed_at| claimed_at <= reclaim_before);
                    let expected_claimable = before.status == mode.status()
                        && lease_available
                        && (!mode.uses_due_claim() || before.ends_at <= claim_time);
                    assert_eq!(
                        claimed.is_some(),
                        expected_claimable,
                        "{trace}: step {step} claim mismatch"
                    );
                    if let Some(row) = claimed {
                        let claim_context = format!("{trace}: step {step}");
                        assert_persisted_claim(
                            pool,
                            &guild_id,
                            &row,
                            &token,
                            claim_time,
                            &claim_context,
                        )
                        .await;
                        active_claimed_at = Some(claim_time);
                        issued_tokens.push(token);
                    }
                }
                ModelOp::ExpireAbandonedClaim => {
                    now_secs += CLAIM_LEASE_SECS;
                }
                ModelOp::ReleaseClaim => {
                    let before = giveaway_row(pool, &guild_id, GIVEAWAY_ID).await;
                    let token = issued_tokens
                        .last()
                        .map(String::as_str)
                        .unwrap_or("unheld-token");
                    let released =
                        store::release_claim(pool, &guild_id, GIVEAWAY_ID, token, at(now_secs))
                            .await?;
                    assert_eq!(
                        released,
                        before.claim_token.as_deref() == Some(token),
                        "{trace}: step {step} release mismatch"
                    );
                    if released {
                        active_claimed_at = None;
                    }
                }
                ModelOp::Extend => {
                    assert_extend_step(
                        pool,
                        &guild_id,
                        GIVEAWAY_ID,
                        now_secs,
                        step,
                        &trace,
                        &mut promised_end,
                    )
                    .await?;
                }
                ModelOp::CommitDraw => {
                    let before = giveaway_row(pool, &guild_id, GIVEAWAY_ID).await;
                    if issued_tokens.len() >= 2 && before.status != "drawn" {
                        let stale_draw = new_draw(&guild_id, GIVEAWAY_ID, at(now_secs));
                        assert_eq!(
                            store::commit_draw_from(
                                pool,
                                &stale_draw,
                                &issued_tokens[0],
                                at(now_secs),
                                mode.status(),
                            )
                            .await?,
                            None,
                            "{trace}: superseded crashed holder must not commit draw"
                        );
                    }
                    let token = issued_tokens
                        .last()
                        .map(String::as_str)
                        .unwrap_or("unheld-token");
                    let draw = new_draw(&guild_id, GIVEAWAY_ID, at(now_secs));
                    let result =
                        store::commit_draw_from(pool, &draw, token, at(now_secs), mode.status())
                            .await;
                    if before.status == "drawn" {
                        assert_refused_repeat_draw(result, &trace);
                        assert_eq!(
                            store::get_draws(pool, &guild_id, GIVEAWAY_ID).await?.len(),
                            1
                        );
                        assert_eq!(
                            giveaway_row(pool, &guild_id, GIVEAWAY_ID).await.status,
                            "drawn"
                        );
                    } else {
                        let committed = result?;
                        let should_commit = before.status == mode.status()
                            && before.claim_token.as_deref() == Some(token);
                        assert_eq!(
                            committed.is_some(),
                            should_commit,
                            "{trace}: step {step} commit mismatch"
                        );
                        if committed.is_some() {
                            active_claimed_at = None;
                            if mode.uses_due_claim() {
                                assert!(
                                    promised_end.is_none_or(|end| end <= at(now_secs)),
                                    "{trace}: drawn at {} before promised end {promised_end:?}",
                                    at(now_secs)
                                );
                            }
                            let owed =
                                store::list_owed_announcements(pool, &guild_id, at(now_secs), 25)
                                    .await?;
                            assert_eq!(owed.len(), 1, "{trace}: committed draw owes announcement");
                        }
                    }
                }
            }
        }
    }

    Ok(())
}

#[tokio::test]
async fn model_checks_open_extend_versus_claim_orders_and_abandoned_claims(
) -> Result<(), sqlx::Error> {
    let Some(fixture) =
        connect("model_checks_open_extend_versus_claim_orders_and_abandoned_claims").await
    else {
        return Ok(());
    };
    run_model_check(fixture.pool(), StartMode::OpenDue).await?;
    run_model_check(fixture.pool(), StartMode::OpenBeforeDeadline).await?;
    fixture.close().await.expect("drop test database");
    Ok(())
}

#[tokio::test]
async fn model_checks_paused_extend_versus_claim_orders_and_abandoned_claims(
) -> Result<(), sqlx::Error> {
    let Some(fixture) =
        connect("model_checks_paused_extend_versus_claim_orders_and_abandoned_claims").await
    else {
        return Ok(());
    };
    run_model_check(fixture.pool(), StartMode::Paused).await?;
    fixture.close().await.expect("drop test database");
    Ok(())
}

#[tokio::test]
async fn extend_waits_on_row_lock_and_refuses_when_claim_commits_first() -> Result<(), sqlx::Error>
{
    let Some(fixture) =
        connect("extend_waits_on_row_lock_and_refuses_when_claim_commits_first").await
    else {
        return Ok(());
    };
    let pool = fixture.pool().clone();
    let peer = fixture.independent_pool().await.expect("independent pool");

    for (idx, (status, initial_end, label)) in [
        ("open", 3_600, "open_due"),
        ("open", 7_200, "open_early"),
        ("paused", 3_600, "paused"),
    ]
    .into_iter()
    .enumerate()
    {
        let guild_id = format!("15503637040000000{idx}");
        let id = format!("gw_lock_{label}");
        store::create_giveaway(&pool, &new_giveaway(&guild_id, &id, at(initial_end))).await?;
        if status == "paused" {
            assert!(store::pause_audited(&pool, &guild_id, &id, Some(STAFF), at(100)).await?);
        }
        let before = giveaway_row(&pool, &guild_id, &id).await;

        let mut claim_tx = pool.begin().await?;
        let locked: Option<(String, String)> = sqlx::query_as(
            "UPDATE giveaways
                SET claim_token = $3, claimed_at = $4, updated_at = $4
              WHERE guild_id = $1 AND id = $2
                AND status = $5 AND claim_token IS NULL
              RETURNING id, xmin::text",
        )
        .bind(&guild_id)
        .bind(&id)
        .bind("raced-claim")
        .bind(at(3_600))
        .bind(status)
        .fetch_optional(&mut *claim_tx)
        .await?;
        let (locked_id, claimed_xmin) = locked.expect("claim transaction acquires target row");
        assert_eq!(locked_id, id);

        let extend_task =
            store::extend_audited(&peer, &guild_id, &id, EXTEND_SECS, Some(STAFF), at(3_601));
        let commit_after_wait = async {
            let observed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    let waiting: bool = sqlx::query_scalar(
                        "SELECT EXISTS (
                            SELECT 1 FROM pg_stat_activity
                             WHERE datname = current_database()
                               AND pid <> pg_backend_pid()
                               AND wait_event_type = 'Lock'
                               AND query ILIKE '%giveaways%'
                        )",
                    )
                    .fetch_one(&pool)
                    .await
                    .expect("observe row lock wait");
                    if waiting {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .is_ok();
            claim_tx.commit().await.expect("commit winning claim");
            observed
        };

        let (extend_result, observed_lock_wait) = tokio::join!(extend_task, commit_after_wait);

        assert!(
            observed_lock_wait,
            "{label}: extend must block on the database row lock held by the claim transaction"
        );
        assert_eq!(
            extend_result?, None,
            "{label}: extend must re-read claim_token after the row lock releases and refuse"
        );
        let after = giveaway_row(&pool, &guild_id, &id).await;
        assert_eq!(after.ends_at, before.ends_at);
        assert_eq!(after.status, status);
        assert_eq!(after.claim_token.as_deref(), Some("raced-claim"));
        assert_eq!(
            row_xmin(&pool, &guild_id, &id).await,
            claimed_xmin,
            "{label}: refused extend must not write a follow-up update"
        );
        assert!(
            extend_audits(&pool, &guild_id, &id).await.is_empty(),
            "{label}: refused concurrent extend must not audit success"
        );
        assert!(
            store::commit_draw_from(
                &pool,
                &new_draw(&guild_id, &id, at(3_602)),
                "raced-claim",
                at(3_602),
                status,
            )
            .await?
            .is_some(),
            "{label}: winning claim still commits its draw"
        );
    }

    peer.close().await;
    fixture.close().await.expect("drop test database");
    Ok(())
}

#[tokio::test]
async fn claim_due_skips_locked_row_and_extend_refuses_abandoned_claims() -> Result<(), sqlx::Error>
{
    let Some(fixture) =
        connect("claim_due_skips_locked_row_and_extend_refuses_abandoned_claims").await
    else {
        return Ok(());
    };
    let pool = fixture.pool().clone();
    let peer = fixture.independent_pool().await.expect("independent pool");

    let guild_lock = "155036370500000001";
    store::create_giveaway(&pool, &new_giveaway(guild_lock, GIVEAWAY_ID, at(3_600))).await?;
    let mut lock_tx = pool.begin().await?;
    let _locked: String =
        sqlx::query_scalar("SELECT id FROM giveaways WHERE guild_id = $1 AND id = $2 FOR UPDATE")
            .bind(guild_lock)
            .bind(GIVEAWAY_ID)
            .fetch_one(&mut *lock_tx)
            .await?;
    sqlx::query(
        "UPDATE giveaways SET ends_at = $3, updated_at = $4 WHERE guild_id = $1 AND id = $2",
    )
    .bind(guild_lock)
    .bind(GIVEAWAY_ID)
    .bind(at(3_600 + EXTEND_SECS))
    .bind(at(3_600))
    .execute(&mut *lock_tx)
    .await?;

    assert_eq!(
        store::claim_due_giveaway(
            &peer,
            guild_lock,
            at(3_600),
            at(3_600 - CLAIM_LEASE_SECS),
            "raced-ticker",
        )
        .await?,
        None,
        "claim_due skips a row locked by an uncommitted update"
    );
    lock_tx.commit().await?;
    assert_eq!(
        store::claim_due_giveaway(
            &peer,
            guild_lock,
            at(3_600),
            at(3_600 - CLAIM_LEASE_SECS),
            "post-extend-ticker",
        )
        .await?,
        None,
        "claim_due respects the newly committed extended deadline"
    );
    let at_deadline = at(3_600 + EXTEND_SECS);
    let claimed_at_deadline = store::claim_due_giveaway(
        &peer,
        guild_lock,
        at_deadline,
        at(3_600 + EXTEND_SECS - CLAIM_LEASE_SECS),
        "at-new-deadline-ticker",
    )
    .await?
    .expect("claim_due claims once the clock reaches the extended deadline");
    assert_persisted_claim(
        &pool,
        guild_lock,
        &claimed_at_deadline,
        "at-new-deadline-ticker",
        at_deadline,
        "at-new-deadline-ticker",
    )
    .await;

    for (idx, mode) in [
        StartMode::OpenDue,
        StartMode::OpenBeforeDeadline,
        StartMode::Paused,
    ]
    .into_iter()
    .enumerate()
    {
        let guild_id = format!("15503637050000001{idx}");
        store::create_giveaway(
            &pool,
            &new_giveaway(&guild_id, GIVEAWAY_ID, at(mode.initial_ends_at_secs())),
        )
        .await?;
        if matches!(mode, StartMode::Paused) {
            assert!(
                store::pause_audited(&pool, &guild_id, GIVEAWAY_ID, Some(STAFF), at(100)).await?
            );
        }
        let initial_token = if mode.uses_due_claim() {
            "crashed-due"
        } else {
            "crashed-end"
        };
        let initial_claim = if mode.uses_due_claim() {
            store::claim_due_giveaway(
                &pool,
                &guild_id,
                at(3_600),
                at(3_600 - CLAIM_LEASE_SECS),
                initial_token,
            )
            .await?
        } else {
            store::claim_specific(
                &pool,
                &guild_id,
                GIVEAWAY_ID,
                at(3_600),
                at(3_600 - CLAIM_LEASE_SECS),
                initial_token,
            )
            .await?
        }
        .expect("initial claim succeeds");

        let claimed = assert_persisted_claim(
            &pool,
            &guild_id,
            &initial_claim,
            initial_token,
            at(3_600),
            &format!("initial claim ({mode:?})"),
        )
        .await;
        let claimed_xmin = row_xmin(&pool, &guild_id, GIVEAWAY_ID).await;

        for attempt_at in [
            3_601,
            3_600 + CLAIM_LEASE_SECS,
            3_600 + CLAIM_LEASE_SECS + 1,
        ] {
            assert_eq!(
                store::extend_giveaway(&pool, &guild_id, GIVEAWAY_ID, EXTEND_SECS, at(attempt_at),)
                    .await?,
                None,
                "system extend must refuse fresh and abandoned claims ({mode:?}, t={attempt_at})"
            );
            assert_eq!(
                store::extend_audited(
                    &pool,
                    &guild_id,
                    GIVEAWAY_ID,
                    EXTEND_SECS,
                    Some(STAFF),
                    at(attempt_at),
                )
                .await?,
                None,
                "audited extend must refuse fresh and abandoned claims ({mode:?}, t={attempt_at})"
            );
            assert_eq!(giveaway_row(&pool, &guild_id, GIVEAWAY_ID).await, claimed);
            assert_eq!(row_xmin(&pool, &guild_id, GIVEAWAY_ID).await, claimed_xmin);
            assert!(extend_audits(&pool, &guild_id, GIVEAWAY_ID)
                .await
                .is_empty());
        }
        wait_for_row_lock_release(&pool, &guild_id, GIVEAWAY_ID).await?;

        let recovered_at = 3_600 + CLAIM_LEASE_SECS + 1;
        let reclaimed = if mode.uses_due_claim() {
            store::claim_due_giveaway(
                &pool,
                &guild_id,
                at(recovered_at),
                at(recovered_at - CLAIM_LEASE_SECS),
                "recovery-worker",
            )
            .await?
        } else {
            store::claim_specific(
                &pool,
                &guild_id,
                GIVEAWAY_ID,
                at(recovered_at),
                at(recovered_at - CLAIM_LEASE_SECS),
                "recovery-worker",
            )
            .await?
        }
        .expect("reclaim succeeds after lease expiry");
        assert_persisted_claim(
            &pool,
            &guild_id,
            &reclaimed,
            "recovery-worker",
            at(recovered_at),
            &format!("reclaimed ({mode:?})"),
        )
        .await;
        assert_eq!(
            store::extend_giveaway(
                &pool,
                &guild_id,
                GIVEAWAY_ID,
                EXTEND_SECS,
                at(recovered_at + 1)
            )
            .await?,
            None,
            "system extend must refuse reclaimed draw claim ({mode:?})"
        );
        assert!(extend_audits(&pool, &guild_id, GIVEAWAY_ID)
            .await
            .is_empty());
        wait_for_row_lock_release(&pool, &guild_id, GIVEAWAY_ID).await?;

        assert!(store::commit_draw_from(
            &pool,
            &new_draw(&guild_id, GIVEAWAY_ID, at(recovered_at + 2)),
            "recovery-worker",
            at(recovered_at + 2),
            mode.status(),
        )
        .await?
        .is_some());
        assert_eq!(
            store::extend_giveaway(
                &pool,
                &guild_id,
                GIVEAWAY_ID,
                EXTEND_SECS,
                at(recovered_at + 3)
            )
            .await?,
            None,
            "system extend must refuse drawn row holding announce claim ({mode:?})"
        );
        assert!(extend_audits(&pool, &guild_id, GIVEAWAY_ID)
            .await
            .is_empty());
    }

    peer.close().await;
    fixture.close().await.expect("drop test database");
    Ok(())
}
