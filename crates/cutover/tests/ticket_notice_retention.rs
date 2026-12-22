//! Cleanup follows the retention period each ticket's opening notice stated.
//! Synthetic rows in a disposable database only.
//!
//! The `old_release_*` statements are the ones release 8110ad0bb runs. It knows
//! no `transcript_notice`, so they stand in for that release before the rollout,
//! during a rolling upgrade and after a rollback.

use sqlx::{postgres::PgPoolOptions, PgPool};
use two_bot_core::funnel::{format_iso_millis, now_millis_for_test, parse_iso_millis};
use two_bot_core::tickets::{
    format_transcript, NoticeRecord, TicketStatus, TranscriptMessage, TranscriptNotice,
    TranscriptSnapshot,
};
use two_bot_cutover::retention::{handle_guild_delete, run_retention, RetentionMode};
use two_bot_cutover::tickets::TicketStore;
use two_bot_testsupport::TestDatabase;

const GUILD: &str = "111111111111111111";
const OTHER_GUILD: &str = "222222222222222222";
const DAY: i64 = 86_400_000;
const V12: &str = "2026-12-02T10:21:42Z";
const OLD_NOTICE: &str =
    "<@1> A staff member will help you.\nTranscripts are retained for 90 days after closing.";

use TranscriptNotice::{NinetyDays, TwoYears};

async fn database() -> Option<TestDatabase> {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert_ne!(
            std::env::var("GITHUB_ACTIONS").as_deref(),
            Ok("true"),
            "CI must configure the ticket retention suite"
        );
        eprintln!("SKIP ticket notice retention: TWO_TEST_DATABASE_URL not set");
        return None;
    };
    Some(
        TestDatabase::create(&url, &sqlx::migrate!("./migrations"))
            .await
            .unwrap(),
    )
}

fn at(iso: &str) -> i64 {
    parse_iso_millis(iso).unwrap()
}

fn store(pool: &PgPool, guild: &str) -> TicketStore {
    TicketStore::new(pool.clone(), guild.to_owned()).unwrap()
}

fn said(content: &str) -> TranscriptSnapshot {
    format_transcript(vec![TranscriptMessage {
        created_at: 0,
        author_tag: "synthetic".into(),
        content: content.into(),
        attachment_urls: vec![],
    }])
}

/// An open ticket in its own channel, before Discord accepted its notice.
async fn choose(tickets: &TicketStore, id: &str, notice: TranscriptNotice) {
    tickets.reserve(id, id, 0, 0).await.unwrap();
    tickets.choose_notice(id, notice).await.unwrap();
    tickets.activate(id, id).await.unwrap();
}

/// An open ticket whose notice Discord accepted. `None` is an older release's.
async fn open(tickets: &TicketStore, id: &str, notice: Option<TranscriptNotice>) {
    if let Some(notice) = notice {
        choose(tickets, id, notice).await;
        tickets.record_delivered_notice(id, notice).await.unwrap();
    } else {
        tickets.reserve(id, id, 0, 0).await.unwrap();
        tickets.activate(id, id).await.unwrap();
    }
}

async fn close(tickets: &TicketStore, id: &str, closed: i64, snapshot: TranscriptSnapshot) {
    tickets.begin_close(id, closed - 1).await.unwrap();
    tickets
        .save_transcript(id, closed - 1, closed, snapshot)
        .await
        .unwrap();
    tickets.finish_cleanup(id, closed + 1).await.unwrap();
}

async fn old_release_open(pool: &PgPool, id: &str, created: i64) {
    sqlx::query("INSERT INTO tickets (id, guild_id, opener_id, status, created_at) VALUES ($1, $2, $1, 'creating', $3)")
        .bind(id).bind(GUILD).bind(format_iso_millis(created)).execute(pool).await.unwrap();
    sqlx::query("UPDATE tickets SET channel_id = $1, claimed_by = NULL, status = 'open', closing_started_at = NULL, closed_at = NULL WHERE guild_id = $2 AND id = $1")
        .bind(id).bind(GUILD).execute(pool).await.unwrap();
}

async fn old_release_close(
    pool: &PgPool,
    id: &str,
    closed: i64,
    snapshot: TranscriptSnapshot,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("INSERT INTO ticket_transcripts (ticket_id, guild_id, channel_id, opener_id, claimed_by, content, message_count, created_at, purge_after) VALUES ($1, $2, $1, $1, NULL, $3, $4, $5, $6)")
        .bind(id).bind(GUILD).bind(snapshot.content).bind(snapshot.message_count)
        .bind(format_iso_millis(closed)).bind(format_iso_millis(closed + 90 * DAY))
        .execute(&mut *tx).await?;
    sqlx::query("UPDATE tickets SET channel_id = $1, claimed_by = NULL, status = 'closed', closing_started_at = $3, closed_at = $4 WHERE guild_id = $2 AND id = $1")
        .bind(id).bind(GUILD).bind(format_iso_millis(closed - 1)).bind(format_iso_millis(closed))
        .execute(&mut *tx).await?;
    tx.commit().await
}

/// `v12` is that release's `V12_EFFECTIVE_AT`.
async fn old_release_purge(pool: &PgPool, now: i64, v12: Option<&str>) -> u64 {
    sqlx::query("DELETE FROM ticket_transcripts AS tt WHERE tt.guild_id = $1 AND CASE WHEN $3::timestamptz IS NULL THEN tt.purge_after::timestamptz <= $2::timestamptz
            ELSE tt.created_at::timestamptz < (($2::timestamptz AT TIME ZONE 'UTC' - interval '2 years') AT TIME ZONE 'UTC')
                OR (tt.created_at::timestamptz < $3::timestamptz AND tt.purge_after::timestamptz < $2::timestamptz) END")
        .bind(GUILD).bind(format_iso_millis(now)).bind(v12)
        .execute(pool).await.unwrap().rows_affected()
}

/// Cleanup keeps `id` at `last` and deletes only it one millisecond later.
async fn expires_right_after(tickets: &TicketStore, id: &str, last: i64) {
    tickets.purge_expired(last).await.unwrap();
    assert!(tickets.transcript_exists(id).await.unwrap(), "{id} early");
    assert_eq!(tickets.purge_expired(last + 1).await.unwrap(), 1, "{id}");
    assert!(!tickets.transcript_exists(id).await.unwrap(), "{id} late");
    assert_eq!(tickets.purge_expired(last + 1).await.unwrap(), 0, "{id}");
}

/// Every ticket opened before the correction was told 90 days.
#[tokio::test]
async fn a_ticket_told_90_days_expires_90_days_after_close() {
    let Some(db) = database().await else { return };
    let tickets = store(db.pool(), GUILD);
    let closed = at("2026-12-10T12:00:00.000Z");
    open(&tickets, "told-90", None).await;
    close(&tickets, "told-90", closed, said("hello")).await;
    expires_right_after(&tickets, "told-90", closed + 90 * DAY - 1).await;
    db.close().await.unwrap();
}

#[tokio::test]
async fn each_notice_sets_its_own_boundary_in_any_session_time_zone() {
    let Some(db) = database().await else { return };
    for zone in ["UTC", "America/New_York", "Asia/Tokyo"] {
        // sqlx asks for UTC when it connects, so change the one connection after.
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(db.pool().connect_options().as_ref().clone())
            .await
            .unwrap();
        sqlx::query("SELECT set_config('TimeZone', $1, false)")
            .bind(zone)
            .execute(&pool)
            .await
            .unwrap();
        let tickets = store(&pool, GUILD);
        for (id, notice, closed, last) in [
            // The 90 days cross a daylight-saving change.
            (
                "recorded-90",
                NinetyDays,
                "2027-02-01T12:00:00.000Z",
                "2027-05-02T11:59:59.999Z",
            ),
            (
                "two-years",
                TwoYears,
                "2027-02-01T12:00:00.000Z",
                "2029-02-01T12:00:00.000Z",
            ),
            (
                "leap-day",
                TwoYears,
                "2028-02-29T12:00:00.000Z",
                "2030-02-28T23:59:59.999Z",
            ),
        ] {
            let id = format!("{id}-{zone}");
            open(&tickets, &id, Some(notice)).await;
            close(&tickets, &id, at(closed), said("hello")).await;
            expires_right_after(&tickets, &id, at(last)).await;
        }
        pool.close().await;
    }
    db.close().await.unwrap();
}

/// Two tickets open a minute apart around the rollout and close together much
/// later. Only the notice tells them apart.
#[tokio::test]
async fn the_rollout_boundary_is_the_notice_and_not_the_open_or_close_date() {
    let Some(db) = database().await else { return };
    let tickets = store(db.pool(), GUILD);
    old_release_open(db.pool(), "before", at("2027-01-10T09:00:00.000Z")).await;
    let before = tickets.get("before").await.unwrap().unwrap();
    assert_eq!(before.notice, NoticeRecord::Unrecorded);
    open(&tickets, "after", Some(TwoYears)).await;
    let closed = at("2027-12-01T00:00:00.000Z");
    close(&tickets, "before", closed, said(OLD_NOTICE)).await;
    close(&tickets, "after", closed, said("hello")).await;
    expires_right_after(&tickets, "before", closed + 90 * DAY - 1).await;
    expires_right_after(&tickets, "after", at("2029-12-01T00:00:00.000Z")).await;
    db.close().await.unwrap();
}

#[tokio::test]
async fn an_interrupted_close_counts_from_the_close_that_completed() {
    let Some(db) = database().await else { return };
    let tickets = store(db.pool(), GUILD);
    for (id, notice) in [("retried-90", None), ("retried-2y", Some(TwoYears))] {
        open(&tickets, id, notice).await;
        let first = at("2027-01-01T00:00:00.000Z");
        tickets.begin_close(id, first).await.unwrap();
        tickets.reopen_interrupted(id, first).await.unwrap();
        let closed = at("2027-06-01T00:00:00.000Z");
        close(&tickets, id, closed, said("hello")).await;
        let last = match notice {
            None => closed + 90 * DAY - 1,
            Some(_) => at("2029-06-01T00:00:00.000Z"),
        };
        expires_right_after(&tickets, id, last).await;
    }
    db.close().await.unwrap();
}

/// A rolled-back release keeps capturing and purging against the new column.
#[tokio::test]
async fn a_rollback_neither_removes_two_year_transcripts_early_nor_rewrites_a_promise() {
    let Some(db) = database().await else { return };
    let tickets = store(db.pool(), GUILD);
    let closed = at("2027-01-10T00:00:00.000Z");
    open(&tickets, "ours", Some(TwoYears)).await;
    close(&tickets, "ours", closed, said("hello")).await;
    open(&tickets, "theirs", Some(TwoYears)).await;
    old_release_close(db.pool(), "theirs", closed, said("hello"))
        .await
        .unwrap();
    open(&tickets, "told-90", None).await;
    old_release_close(db.pool(), "told-90", closed, said(OLD_NOTICE))
        .await
        .unwrap();

    let overdue = closed + 100 * DAY;
    assert_eq!(old_release_purge(db.pool(), overdue, Some(V12)).await, 0);
    assert_eq!(tickets.purge_expired(overdue).await.unwrap(), 1);
    assert!(!tickets.transcript_exists("told-90").await.unwrap());

    let last = at("2029-01-10T00:00:00.000Z");
    assert_eq!(old_release_purge(db.pool(), last, Some(V12)).await, 0);
    assert_eq!(tickets.purge_expired(last).await.unwrap(), 0);
    // Without V12_EFFECTIVE_AT the old release trusts `purge_after` alone.
    assert_eq!(old_release_purge(db.pool(), last - 1, None).await, 0);
    assert_eq!(tickets.purge_expired(last + 1).await.unwrap(), 2);
    db.close().await.unwrap();
}

/// The old release's close deletes the channel, and with it the only proof of
/// what the opener was told. A transcript cannot settle a two-year ticket when
/// it shows a 90-day notice, was cut short, or belongs to a notice whose
/// delivery is unproven. Refusing it keeps the ticket for the next release.
#[tokio::test]
async fn an_old_release_cannot_close_a_two_year_ticket_it_may_have_told_90_days() {
    let Some(db) = database().await else { return };
    let tickets = store(db.pool(), GUILD);
    let closed = at("2027-01-10T00:00:00.000Z");
    let cut = TranscriptSnapshot {
        content: "hello\n[transcript truncated]".into(),
        message_count: 1000,
    };
    for (id, confirmed, snapshot, notice) in [
        ("reposted", true, said(OLD_NOTICE), NinetyDays),
        ("cut", true, cut.clone(), NinetyDays),
        ("cut-2y", true, cut.clone(), TwoYears),
        ("unconfirmed", false, said("hello"), NinetyDays),
        ("unconfirmed-2y", false, said("hello"), TwoYears),
    ] {
        choose(&tickets, id, TwoYears).await;
        if confirmed {
            tickets.record_delivered_notice(id, TwoYears).await.unwrap();
        }
        let begun = tickets.begin_close(id, closed - 1).await.unwrap();
        let refused = old_release_close(db.pool(), id, closed, snapshot.clone()).await;
        let code = refused.unwrap_err().into_database_error().unwrap();
        assert_eq!(code.code().as_deref(), Some("55000"), "{id}");
        assert_eq!(tickets.get(id).await.unwrap().unwrap(), begun);

        // That release reopens the ticket. The next one reads the channel.
        tickets.reopen_interrupted(id, closed - 1).await.unwrap();
        tickets.record_delivered_notice(id, notice).await.unwrap();
        close(&tickets, id, closed + DAY, snapshot).await;
        let last = match notice {
            NinetyDays => closed + 91 * DAY - 1,
            TwoYears => at("2029-01-11T00:00:00.000Z"),
        };
        expires_right_after(&tickets, id, last).await;
    }
    // The old release still closes every other ticket.
    for (id, notice) in [("none", None), ("told-90", Some(NinetyDays))] {
        open(&tickets, id, notice).await;
        old_release_close(db.pool(), id, closed, cut.clone())
            .await
            .unwrap();
        expires_right_after(&tickets, id, closed + 90 * DAY - 1).await;
    }
    db.close().await.unwrap();
}

/// The database and this release compute one two-year deadline.
#[tokio::test]
async fn an_old_release_saves_a_two_year_transcript_with_its_real_deadline() {
    let Some(db) = database().await else { return };
    let tickets = store(db.pool(), GUILD);
    for closed in [
        "2026-12-22T01:02:03.004Z",
        "2027-03-01T00:00:00.000Z",
        "2028-02-28T23:59:59.999Z",
        "2028-02-29T00:00:00.000Z",
        "2028-02-29T23:59:59.999Z",
    ] {
        open(&tickets, closed, Some(TwoYears)).await;
        old_release_close(db.pool(), closed, at(closed), said("hello"))
            .await
            .unwrap();
        let purge_after: String =
            sqlx::query_scalar("SELECT purge_after FROM ticket_transcripts WHERE ticket_id = $1")
                .bind(closed)
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(at(&purge_after), TwoYears.deadline(at(closed)), "{closed}");
    }
    db.close().await.unwrap();
}

/// The first bot stamped `closed_at` when it deleted the channel, after the
/// capture. A crash between its two writes left no close time at all.
#[tokio::test]
async fn the_recorded_close_wins_over_the_capture_time_when_both_exist() {
    let Some(db) = database().await else { return };
    let tickets = store(db.pool(), GUILD);
    let captured = at("2027-01-10T00:00:00.000Z");
    for (id, notice) in [("late-90", None), ("late-2y", Some(TwoYears))] {
        open(&tickets, id, notice).await;
        close(&tickets, id, captured, said("hello")).await;
        sqlx::query("UPDATE tickets SET closed_at = $2 WHERE id = $1")
            .bind(id)
            .bind(format_iso_millis(captured + 3 * DAY))
            .execute(db.pool())
            .await
            .unwrap();
    }
    for (id, notice) in [("crashed-90", None), ("crashed-2y", Some(TwoYears))] {
        open(&tickets, id, notice).await;
        old_release_close(db.pool(), id, captured, said("hello"))
            .await
            .unwrap();
        sqlx::query("UPDATE tickets SET status = 'closing', closed_at = NULL WHERE id = $1")
            .bind(id)
            .execute(db.pool())
            .await
            .unwrap();
    }
    expires_right_after(&tickets, "crashed-90", captured + 90 * DAY - 1).await;
    let reconciled = tickets.get("crashed-90").await.unwrap().unwrap();
    assert_eq!(reconciled.status, TicketStatus::CleanupPending);
    assert_eq!(reconciled.closed_at, Some(captured));
    let untouched = tickets.get("crashed-2y").await.unwrap().unwrap();
    assert_eq!(untouched.status, TicketStatus::Closing);
    expires_right_after(&tickets, "late-90", captured + 93 * DAY - 1).await;
    expires_right_after(&tickets, "crashed-2y", at("2029-01-10T00:00:00.000Z")).await;
    expires_right_after(&tickets, "late-2y", at("2029-01-13T00:00:00.000Z")).await;
    db.close().await.unwrap();
}

#[tokio::test]
async fn guild_fence_member_erasure_and_server_cleanup_ignore_the_notice() {
    let Some(db) = database().await else { return };
    let closed = at("2027-01-10T00:00:00.000Z");
    let here = store(db.pool(), GUILD);
    let there = store(db.pool(), OTHER_GUILD);
    for (tickets, prefix) in [(&here, "here"), (&there, "there")] {
        for (suffix, notice) in [
            ("90", None),
            ("2y", Some(TwoYears)),
            ("2y-kept", Some(TwoYears)),
        ] {
            let id = format!("{prefix}-{suffix}");
            open(tickets, &id, notice).await;
            close(tickets, &id, closed, said("hello")).await;
        }
    }
    assert_eq!(here.purge_expired(closed + 90 * DAY).await.unwrap(), 1);
    assert!(there.transcript_exists("there-90").await.unwrap());

    assert_eq!(here.erase_member("here-2y").await.unwrap(), 1);
    assert!(!here.transcript_exists("here-2y").await.unwrap());
    assert!(here.transcript_exists("here-2y-kept").await.unwrap());

    assert!(handle_guild_delete(db.pool(), OTHER_GUILD, None)
        .await
        .unwrap());
    run_retention(db.pool(), RetentionMode::Execute)
        .await
        .unwrap();
    let left: Vec<String> = sqlx::query_scalar("SELECT ticket_id FROM ticket_transcripts")
        .fetch_all(db.pool())
        .await
        .unwrap();
    assert_eq!(left, ["here-2y-kept"]);
    db.close().await.unwrap();
}

/// Choosing two years is not a promise. Nothing saves a transcript, and so
/// nothing sets a deadline, until the notice is known to have arrived.
#[tokio::test]
async fn an_unconfirmed_notice_saves_no_transcript_in_any_release() {
    let Some(db) = database().await else { return };
    let tickets = store(db.pool(), GUILD);
    let closed = at("2027-01-10T00:00:00.000Z");
    choose(&tickets, "ticket", TwoYears).await;
    let begun = tickets.begin_close("ticket", closed - 1).await.unwrap();
    assert_eq!(begun.notice, NoticeRecord::TwoYearsUnconfirmed);
    let saved = tickets
        .save_transcript("ticket", closed - 1, closed, said("hello"))
        .await;
    assert!(saved.is_err());
    for purge_after in [closed + 90 * DAY, TwoYears.deadline(closed)] {
        let saved = sqlx::query("INSERT INTO ticket_transcripts (ticket_id, guild_id, channel_id, opener_id, content, message_count, created_at, purge_after) VALUES ('ticket', $1, 'ticket', 'ticket', 'hello', 1, $2, $3)")
            .bind(GUILD).bind(format_iso_millis(closed)).bind(format_iso_millis(purge_after))
            .execute(db.pool()).await;
        let code = saved.unwrap_err().into_database_error().unwrap();
        assert_eq!(code.code().as_deref(), Some("55000"));
    }
    assert_eq!(tickets.get("ticket").await.unwrap().unwrap(), begun);
    assert!(!tickets.transcript_exists("ticket").await.unwrap());
    db.close().await.unwrap();
}

#[tokio::test]
async fn a_delivered_notice_only_ever_shortens_and_unknown_values_are_refused() {
    let Some(db) = database().await else { return };
    let tickets = store(db.pool(), GUILD);
    choose(&tickets, "ticket", TwoYears).await;
    for (posted, kept) in [
        (TwoYears, NoticeRecord::TwoYears),
        (NinetyDays, NoticeRecord::NinetyDays),
        (TwoYears, NoticeRecord::NinetyDays),
    ] {
        let ticket = tickets
            .record_delivered_notice("ticket", posted)
            .await
            .unwrap();
        assert_eq!(ticket.notice, kept);
        assert_eq!(tickets.get("ticket").await.unwrap().unwrap(), ticket);
    }
    // A ticket that is already open keeps the notice it was opened with.
    assert!(tickets.choose_notice("ticket", TwoYears).await.is_err());
    assert!(
        sqlx::query("UPDATE tickets SET transcript_notice = '3 years'")
            .execute(db.pool())
            .await
            .is_err()
    );
    db.close().await.unwrap();
}

/// One line per group: transcripts, earliest deadline in whole days from now,
/// and how many are overdue.
async fn preflight(db: &TestDatabase, v12_days_ago: i64, write: &str) -> Result<String, String> {
    let file = include_str!("../../../sql/ticket_transcript_preflight.sql");
    let file = file.replace("ROLLBACK;", &format!("{write}\nROLLBACK;"));
    let options = db.pool().connect_options();
    let v12 = format_iso_millis(now_millis_for_test() - v12_days_ago * DAY);
    let mut psql = tokio::process::Command::new("psql")
        .args(["-X", "-q", "-A", "-t", "-w", "-v"])
        .arg(format!("v12_effective_at={v12}"))
        .env("PGHOST", options.get_host())
        .env("PGPORT", options.get_port().to_string())
        .env("PGUSER", options.get_username())
        .env("PGDATABASE", options.get_database().unwrap())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("run the preflight with the CI PostgreSQL client");
    let mut stdin = psql.stdin.take().unwrap();
    tokio::io::AsyncWriteExt::write_all(&mut stdin, file.as_bytes())
        .await
        .unwrap();
    drop(stdin);
    let out = psql.wait_with_output().await.unwrap();
    if !out.status.success() {
        return Err(String::from_utf8(out.stderr).unwrap());
    }
    let lines = String::from_utf8(out.stdout).unwrap();
    let lines = lines.lines().map(|line| {
        let [group, transcripts, earliest, overdue] = line.split('|').collect::<Vec<_>>()[..]
        else {
            panic!("{line}")
        };
        let days = parse_iso_millis(earliest).map(|at| {
            (at - now_millis_for_test() + DAY / 2)
                .div_euclid(DAY)
                .to_string()
        });
        let days = days.unwrap_or_else(|| "-".into());
        format!("{group} {transcripts} {days} {overdue}")
    });
    Ok(lines.collect::<Vec<_>>().join("\n"))
}

/// The preflight separates transcripts that the old release already deletes
/// from those only the corrected rule deletes, and it counts what the next
/// cleanup removes. It writes nothing and names nobody.
#[tokio::test]
async fn the_preflight_counts_what_cleanup_will_delete_without_writing() {
    let Some(db) = database().await else { return };
    let tickets = store(db.pool(), GUILD);
    let now = now_millis_for_test();
    for (days_ago, notice) in [
        (101, None),
        (95, Some(NinetyDays)),
        (89, None),
        (10, None),
        (95, Some(TwoYears)),
        (800, Some(TwoYears)),
    ] {
        let told = notice.map_or("unrecorded", TranscriptNotice::period);
        let id = format!("{told}, {days_ago} days ago");
        open(&tickets, &id, notice).await;
        close(&tickets, &id, now - days_ago * DAY, said("hello")).await;
    }
    // Without a stored close time, the capture's own deadline counts.
    sqlx::query(
        "UPDATE tickets SET status = 'closing', closed_at = NULL WHERE id = 'unrecorded, 89 days ago'",
    )
    .execute(db.pool())
    .await
    .unwrap();

    // Two years are 730 or 731 days, whatever day this test runs.
    let left = |days_ago| (TwoYears.deadline(now - days_ago * DAY) - now).div_euclid(DAY);
    let ended = left(800);
    let long_ago = format!("previously_due 1 -11 1\nnewly_affected 3 -5 1\ntwo_years 2 {ended} 1");
    let recent = format!("previously_due 3 -11 2\nnewly_affected 1 80 0\ntwo_years 2 {ended} 1");
    assert_eq!(preflight(&db, 100, "").await.unwrap(), long_ago);
    assert_eq!(preflight(&db, 50, "").await.unwrap(), recent);

    for write in [
        "DELETE FROM public.ticket_transcripts;",
        "UPDATE public.tickets SET transcript_notice = NULL;",
    ] {
        let refused = preflight(&db, 50, write).await.unwrap_err();
        assert!(refused.contains("read-only transaction"), "{refused}");
    }
    assert_eq!(preflight(&db, 50, "").await.unwrap(), recent);
    assert_eq!(tickets.purge_expired(now).await.unwrap(), 2 + 1);

    let kept = left(95);
    let after = format!("previously_due 1 1 0\nnewly_affected 1 80 0\ntwo_years 1 {kept} 0");
    assert_eq!(preflight(&db, 50, "").await.unwrap(), after);

    // It also runs before the migration, when no notice is recorded.
    sqlx::raw_sql(
        "DROP TRIGGER trg_ticket_transcript_keep_promise ON ticket_transcripts;
         ALTER TABLE tickets DROP COLUMN transcript_notice;
         DELETE FROM ticket_transcripts WHERE ticket_id = '2 years, 95 days ago';",
    )
    .execute(db.pool())
    .await
    .unwrap();
    let before = "previously_due 1 1 0\nnewly_affected 1 80 0\ntwo_years 0 - 0";
    assert_eq!(preflight(&db, 50, "").await.unwrap(), before);
    db.close().await.unwrap();
}
