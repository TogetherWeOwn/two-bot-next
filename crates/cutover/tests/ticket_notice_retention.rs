//! Cleanup follows the retention period each ticket's opening notice stated, and
//! Discord's receipt for that notice. No rule reads a message or a transcript.
//! Synthetic rows in a disposable database only.
//!
//! The `old_release_*` statements are the ones release 8110ad0bb runs. It knows
//! no notice columns, so they stand in for that release before the rollout,
//! during a rolling upgrade and after a rollback.

use sqlx::{PgPool, postgres::PgPoolOptions};
use two_bot_core::funnel::{format_iso_millis, now_millis_for_test, parse_iso_millis};
use two_bot_core::tickets::{
    NoticeDelivery, TicketStatus, TranscriptMessage, TranscriptNotice, TranscriptSnapshot,
    format_transcript,
};
use two_bot_cutover::RestClient;
use two_bot_cutover::backfill_history::read_bounded_page;
use two_bot_cutover::backfill_metadata::HistoryChannel;
use two_bot_cutover::retention::{
    RetentionMode, handle_guild_delete, request_user_deletion, run_retention,
};
use two_bot_cutover::tickets::TicketStore;
use two_bot_testsupport::TestDatabase;

const GUILD: &str = "111111111111111111";
const OTHER_GUILD: &str = "222222222222222222";
const DAY: i64 = 86_400_000;
const V12: &str = "2026-12-02T10:21:42Z";
const RECEIPT: &str = "444444444444444444";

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

/// The bot has started to send this ticket's notice and knows no answer yet.
async fn send(tickets: &TicketStore, id: &str, notice: TranscriptNotice) {
    tickets.reserve(id, id, 0, 0).await.unwrap();
    tickets.choose_notice(id, notice).await.unwrap();
    tickets.start_notice(id, id).await.unwrap();
}

/// An open ticket whose notice Discord accepted. `None` is an older release's.
async fn open(tickets: &TicketStore, id: &str, notice: Option<TranscriptNotice>) {
    if let Some(notice) = notice {
        send(tickets, id, notice).await;
        tickets.confirm_notice(id, RECEIPT).await.unwrap();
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

async fn old_release_reserve(pool: &PgPool, id: &str, created: i64) {
    sqlx::query("INSERT INTO tickets (id, guild_id, opener_id, status, created_at) VALUES ($1, $2, $1, 'creating', $3)")
        .bind(id).bind(GUILD).bind(format_iso_millis(created)).execute(pool).await.unwrap();
}

async fn old_release_open(pool: &PgPool, id: &str, created: i64) {
    old_release_reserve(pool, id, created).await;
    sqlx::query("UPDATE tickets SET channel_id = $1, claimed_by = NULL, status = 'open', closing_started_at = NULL, closed_at = NULL WHERE guild_id = $2 AND id = $1")
        .bind(id).bind(GUILD).execute(pool).await.unwrap();
}

async fn old_release_close(pool: &PgPool, id: &str, closed: i64) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("INSERT INTO ticket_transcripts (ticket_id, guild_id, channel_id, opener_id, claimed_by, content, message_count, created_at, purge_after) VALUES ($1, $2, $1, $1, NULL, 'hello', 1, $3, $4)")
        .bind(id).bind(GUILD)
        .bind(format_iso_millis(closed)).bind(format_iso_millis(closed + 90 * DAY))
        .execute(&mut *tx).await?;
    sqlx::query("UPDATE tickets SET channel_id = $1, claimed_by = NULL, status = 'closed', closing_started_at = $3, closed_at = $4 WHERE guild_id = $2 AND id = $1")
        .bind(id).bind(GUILD).bind(format_iso_millis(closed - 1)).bind(format_iso_millis(closed))
        .execute(&mut *tx).await?;
    tx.commit().await
}

/// The database refuses this transcript, and nothing about the ticket changes.
async fn refused_close(tickets: &TicketStore, pool: &PgPool, id: &str, closed: i64) {
    let before = tickets.get(id).await.unwrap();
    let refused = old_release_close(pool, id, closed).await.unwrap_err();
    let refused = refused.into_database_error().unwrap();
    assert_eq!(refused.code().as_deref(), Some("55000"), "{id}");
    assert_eq!(tickets.get(id).await.unwrap(), before);
    assert!(!tickets.transcript_exists(id).await.unwrap());
}

/// Let a row exist that the database refuses, to see what cleanup makes of it.
async fn drop_guards(pool: &PgPool) {
    sqlx::raw_sql(
        "ALTER TABLE ticket_transcripts DISABLE TRIGGER USER;
         ALTER TABLE tickets DROP CONSTRAINT tickets_notice_progress_check;",
    )
    .execute(pool)
    .await
    .unwrap();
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
                "over-leap-day",
                NinetyDays,
                "2028-02-01T12:00:00.000Z",
                "2028-05-01T11:59:59.999Z",
            ),
            (
                "on-leap-day",
                NinetyDays,
                "2028-02-29T12:00:00.000Z",
                "2028-05-29T11:59:59.999Z",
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
    assert_eq!(before.notice, None);
    open(&tickets, "after", Some(TwoYears)).await;
    let closed = at("2027-12-01T00:00:00.000Z");
    close(&tickets, "before", closed, said("hello")).await;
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

/// A rolled-back release keeps closing and purging every ticket it told 90 days.
/// It can neither close a two-year ticket nor expire its transcript early.
#[tokio::test]
async fn a_rollback_keeps_both_promises() {
    let Some(db) = database().await else { return };
    let tickets = store(db.pool(), GUILD);
    let closed = at("2027-01-10T00:00:00.000Z");
    open(&tickets, "ours", Some(TwoYears)).await;
    close(&tickets, "ours", closed, said("hello")).await;
    open(&tickets, "theirs", Some(TwoYears)).await;
    let begun = tickets.begin_close("theirs", closed - 1).await.unwrap();
    refused_close(&tickets, db.pool(), "theirs", closed).await;
    for (id, notice) in [("unrecorded", None), ("told-90", Some(NinetyDays))] {
        open(&tickets, id, notice).await;
        old_release_close(db.pool(), id, closed).await.unwrap();
    }

    let overdue = closed + 100 * DAY;
    assert_eq!(old_release_purge(db.pool(), overdue, Some(V12)).await, 0);
    assert_eq!(tickets.purge_expired(overdue).await.unwrap(), 2);
    assert!(tickets.transcript_exists("ours").await.unwrap());

    // The next release reopens the ticket and closes it.
    let started = begun.closing_started_at.unwrap();
    tickets.reopen_interrupted("theirs", started).await.unwrap();
    close(&tickets, "theirs", overdue, said("hello")).await;

    let last = at("2029-01-10T00:00:00.000Z");
    assert_eq!(old_release_purge(db.pool(), last, Some(V12)).await, 0);
    // Without V12_EFFECTIVE_AT the old release trusts `purge_after` alone.
    assert_eq!(old_release_purge(db.pool(), last - 1, None).await, 0);
    expires_right_after(&tickets, "ours", last).await;
    expires_right_after(&tickets, "theirs", at("2029-04-20T00:00:00.000Z")).await;
    db.close().await.unwrap();
}

/// An open two-year ticket keeps its channel where older releases do not look, so
/// they can neither post in it nor find it from a button. The database holds every
/// writer to that. All other tickets stay where those releases expect them.
#[tokio::test]
async fn older_releases_cannot_find_the_channel_of_an_open_two_year_ticket() {
    let Some(db) = database().await else { return };
    let tickets = store(db.pool(), GUILD);
    let found = |id: &'static str| {
        sqlx::query_scalar::<_, String>("SELECT id FROM tickets WHERE channel_id = $1")
            .bind(id)
            .fetch_optional(db.pool())
    };
    let set = |change: &str| {
        let sql = format!("UPDATE tickets SET {change} WHERE id = 'ticket'");
        sqlx::query(sqlx::AssertSqlSafe(sql)).execute(db.pool())
    };
    send(&tickets, "ticket", TwoYears).await;
    assert!(found("ticket").await.unwrap().is_some());
    assert!(
        set("transcript_notice_receipt = '1', status = 'open'")
            .await
            .is_err()
    );

    tickets.confirm_notice("ticket", RECEIPT).await.unwrap();
    tickets.claim("ticket", "staff").await.unwrap();
    assert_eq!(found("ticket").await.unwrap(), None);
    let ours = tickets.by_channel("ticket").await.unwrap().unwrap();
    assert_eq!(ours.channel_id.as_deref(), Some("ticket"));
    assert_eq!(tickets.recoverable().await.unwrap(), [ours]);
    for change in ["channel_id = 'ticket'", "protected_channel_id = NULL"] {
        assert!(set(change).await.is_err(), "{change}");
    }

    // An older release may finish an interrupted close, but not reopen it.
    let started = at("2027-01-10T00:00:00.000Z");
    tickets.begin_close("ticket", started).await.unwrap();
    assert!(found("ticket").await.unwrap().is_some());
    assert!(set("channel_id = 'ticket', status = 'open'").await.is_err());
    tickets.reopen_interrupted("ticket", started).await.unwrap();
    assert_eq!(found("ticket").await.unwrap(), None);
    close(&tickets, "ticket", started + 2, said("hello")).await;
    assert!(found("ticket").await.unwrap().is_some());

    for (id, notice) in [("unrecorded", None), ("told-90", Some(NinetyDays))] {
        open(&tickets, id, notice).await;
        assert!(found(id).await.unwrap().is_some());
        old_release_close(db.pool(), id, started).await.unwrap();
    }
    db.close().await.unwrap();
}

/// Until Discord's receipt is stored, no release can open the ticket or save its
/// transcript, so no deadline is ever chosen for it. An older release cannot undo
/// the opening either once a send started, because the notice may have arrived. A
/// row that got past every guard is still never deleted for its age.
#[tokio::test]
async fn an_unproven_notice_opens_nothing_and_sets_no_deadline() {
    let Some(db) = database().await else { return };
    let tickets = store(db.pool(), GUILD);
    let closed = at("2027-01-10T00:00:00.000Z");
    let unproven = [
        ("chosen-90", NinetyDays, false),
        ("chosen-2y", TwoYears, false),
        ("sent-90", NinetyDays, true),
        ("sent-2y", TwoYears, true),
    ];
    for (id, notice, sent) in unproven {
        if sent {
            send(&tickets, id, notice).await;
        } else {
            tickets.reserve(id, id, 0, 0).await.unwrap();
            tickets.choose_notice(id, notice).await.unwrap();
        }
        let ticket = tickets.get(id).await.unwrap().unwrap();
        let delivery = [NoticeDelivery::NotSent, NoticeDelivery::Unknown];
        let recorded = ticket.notice.clone().unwrap();
        assert_eq!(recorded.delivery, delivery[usize::from(sent)]);
        assert_eq!((recorded.terms, ticket.promised()), (notice, None));

        assert!(tickets.activate(id, id).await.is_err());
        assert!(tickets.begin_close(id, closed).await.is_err());
        for (status, refused) in [
            ("open", true),
            ("closing", true),
            ("cleanup_pending", sent),
            ("creating", false),
        ] {
            let forced = sqlx::query("UPDATE tickets SET status = $2 WHERE id = $1")
                .bind(id)
                .bind(status)
                .execute(db.pool())
                .await;
            assert_eq!(forced.is_err(), refused, "{id} {status}");
        }
        refused_close(&tickets, db.pool(), id, closed).await;
    }

    drop_guards(db.pool()).await;
    for (id, ..) in unproven {
        old_release_close(db.pool(), id, closed).await.unwrap();
    }
    let much_later = at("2099-01-01T00:00:00.000Z");
    assert_eq!(tickets.purge_expired(much_later).await.unwrap(), 0);
    db.close().await.unwrap();
}

/// The first receipt opens the ticket and stays. Another one for the same ticket
/// changes nothing, whenever it arrives. One that comes after the opening was
/// undone does not bring the ticket back.
#[tokio::test]
async fn receipts_can_repeat_race_a_close_or_come_too_late() {
    let Some(db) = database().await else { return };
    let tickets = store(db.pool(), GUILD);
    let closed = at("2027-01-10T00:00:00.000Z");
    let receipt = |id: &'static str| {
        let pool = db.pool().clone();
        async move {
            sqlx::query_as::<_, (String, Option<String>)>(
                "SELECT status, transcript_notice_receipt FROM tickets WHERE id = $1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    send(&tickets, "ticket", TwoYears).await;
    assert_eq!(receipt("ticket").await.1.as_deref(), Some("unknown"));

    // A close and two receipts at once. The close needs a receipt first.
    let (close_first, one, two) = tokio::join!(
        tickets.begin_close("ticket", closed - 1),
        tickets.confirm_notice("ticket", RECEIPT),
        tickets.confirm_notice("ticket", RECEIPT),
    );
    assert!(one.is_ok() && two.is_ok());
    if close_first.is_err() {
        tickets.begin_close("ticket", closed - 1).await.unwrap();
    }
    tickets
        .confirm_notice("ticket", "555555555555555555")
        .await
        .unwrap();
    let expected = ("closing".to_owned(), Some(RECEIPT.to_owned()));
    assert_eq!(receipt("ticket").await, expected);
    tickets
        .save_transcript("ticket", closed - 1, closed, said("hello"))
        .await
        .unwrap();
    tickets.finish_cleanup("ticket", closed + 1).await.unwrap();
    expires_right_after(&tickets, "ticket", at("2029-01-10T00:00:00.000Z")).await;

    send(&tickets, "undone", TwoYears).await;
    tickets.queue_open_rollback("undone", closed).await.unwrap();
    assert!(tickets.confirm_notice("undone", RECEIPT).await.is_err());
    tickets.finish_cleanup("undone", closed).await.unwrap();
    assert!(tickets.confirm_notice("undone", RECEIPT).await.is_err());
    assert_eq!(receipt("undone").await, ("closed".to_owned(), None));
    db.close().await.unwrap();
}

/// The terms are fixed before the channel exists, and only known values fit.
#[tokio::test]
async fn terms_never_change_and_unknown_values_are_refused() {
    let Some(db) = database().await else { return };
    let tickets = store(db.pool(), GUILD);
    open(&tickets, "ticket", Some(TwoYears)).await;
    assert!(tickets.choose_notice("ticket", NinetyDays).await.is_err());
    assert!(tickets.start_notice("ticket", "ticket").await.is_err());
    for change in [
        "transcript_notice = '3 years'",
        "transcript_notice = NULL",
        "transcript_notice_receipt = NULL",
        "transcript_notice_receipt = 'unknown'",
        "transcript_notice_receipt = 'yes'",
    ] {
        let sql = format!("UPDATE tickets SET {change}");
        let changed = sqlx::query(sqlx::AssertSqlSafe(sql)).execute(db.pool());
        assert!(changed.await.is_err(), "{change}");
    }
    db.close().await.unwrap();
}

/// Without the transcript's text, the refusal, the preflight and the cleanup
/// still work, because none of them reads it. The column is gone, not empty.
#[tokio::test]
async fn no_deadline_or_refusal_needs_the_text_of_a_transcript() {
    let Some(db) = database().await else { return };
    let tickets = store(db.pool(), GUILD);
    let now = now_millis_for_test();
    for (id, notice, days_ago) in [
        ("told-90", None, 95),
        ("told-90-later", None, 10),
        ("two-years", Some(TwoYears), 95),
        ("two-years-ended", Some(TwoYears), 800),
    ] {
        open(&tickets, id, notice).await;
        close(&tickets, id, now - days_ago * DAY, said("hello")).await;
    }
    open(&tickets, "open-2y", Some(TwoYears)).await;
    open(&tickets, "open-90", None).await;
    sqlx::raw_sql("ALTER TABLE ticket_transcripts DROP COLUMN content")
        .execute(db.pool())
        .await
        .unwrap();

    let save = |id: &'static str| {
        sqlx::query("INSERT INTO ticket_transcripts (ticket_id, guild_id, channel_id, opener_id, message_count, created_at, purge_after) VALUES ($1, $2, $1, $1, 1, $3, $4)")
            .bind(id).bind(GUILD).bind(format_iso_millis(now)).bind(format_iso_millis(now + 90 * DAY)).execute(db.pool())
    };
    let refused = save("open-2y").await.unwrap_err();
    let refused = refused.into_database_error().unwrap();
    assert_eq!(refused.code().as_deref(), Some("55000"));
    save("open-90").await.unwrap();

    let counted = preflight(&db, 50, "").await.unwrap().transcripts;
    assert!(counted.starts_with("previously_due 1 1 -5 1\nnewly_affected 2 2 "));
    assert_eq!(tickets.purge_expired(now).await.unwrap(), 2);
    for (id, kept) in [
        ("told-90", false),
        ("told-90-later", true),
        ("two-years", true),
        ("two-years-ended", false),
    ] {
        assert_eq!(tickets.transcript_exists(id).await.unwrap(), kept, "{id}");
    }
    db.close().await.unwrap();
}

/// A restore puts rows back as they were, receipts included. Their deadlines
/// still run from the recorded close, so the next cleanup, however late, deletes
/// exactly what is overdue.
#[tokio::test]
async fn restored_rows_keep_their_proof_and_their_deadline() {
    let Some(db) = database().await else { return };
    let tickets = store(db.pool(), GUILD);
    let closed = at("2027-01-10T00:00:00.000Z");
    for (id, notice) in [("90", None), ("2y", Some(TwoYears))] {
        open(&tickets, id, notice).await;
        close(&tickets, id, closed, said("hello")).await;
    }
    send(&tickets, "interrupted", TwoYears).await;
    sqlx::raw_sql(
        "CREATE TEMP TABLE saved_tickets AS SELECT * FROM tickets;
         CREATE TEMP TABLE saved_transcripts AS SELECT * FROM ticket_transcripts;
         DELETE FROM tickets;
         INSERT INTO tickets SELECT * FROM saved_tickets;
         INSERT INTO ticket_transcripts SELECT * FROM saved_transcripts;",
    )
    .execute(&mut *db.pool().acquire().await.unwrap())
    .await
    .unwrap();

    let interrupted = tickets.get("interrupted").await.unwrap().unwrap();
    assert_eq!(interrupted.promised(), None);
    let much_later = closed + 400 * DAY;
    assert_eq!(tickets.purge_expired(much_later).await.unwrap(), 1);
    assert!(!tickets.transcript_exists("90").await.unwrap());
    expires_right_after(&tickets, "2y", at("2029-01-10T00:00:00.000Z")).await;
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
        close(&tickets, id, captured, said("hello")).await;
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

    assert!(
        handle_guild_delete(db.pool(), OTHER_GUILD, None)
            .await
            .unwrap()
    );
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

/// The preflight's tables, one line per row. A time reads as how far away it is, in
/// whole days for transcripts and in whole hours elsewhere.
#[derive(Debug, PartialEq)]
struct Preflight {
    transcripts: String,
    notices: String,
    deadlines: String,
    history: String,
    late_returns: String,
}

const PREFLIGHT: &str = include_str!("../../../sql/ticket_transcript_preflight.sql");

async fn psql(db: &TestDatabase, v12: &str, file: &str) -> Result<String, String> {
    let options = db.pool().connect_options();
    let mut psql = tokio::process::Command::new("psql")
        .args(["-X", "-q", "-A", "-t", "-w", "-v"])
        .arg(format!("v12_effective_at={v12}"))
        .env("PGHOST", options.get_host())
        .env("PGPORT", options.get_port().to_string())
        .env("PGUSER", options.get_username())
        .env("PGDATABASE", options.get_database().unwrap())
        .env("PGTZ", "America/New_York")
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
    Ok(String::from_utf8(out.stdout).unwrap())
}

async fn preflight(db: &TestDatabase, v12_days_ago: i64, write: &str) -> Result<Preflight, String> {
    let v12 = format_iso_millis(now_millis_for_test() - v12_days_ago * DAY);
    let file = PREFLIGHT.replace("ROLLBACK;", &format!("{write}\nROLLBACK;"));
    let printed = psql(db, &v12, &file).await?;
    let stored: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM tickets UNION SELECT opener_id FROM tickets
         UNION SELECT user_id FROM retention_deletion_requests",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    let made_up = [GUILD, OTHER_GUILD, RECEIPT, "hello"].map(str::to_owned);
    for value in stored.iter().chain(&made_up) {
        assert!(!printed.contains(value), "{value} in {printed}");
    }

    let mut lines = printed.lines();
    let mut table = |rows: usize, unit: i64| {
        let line = |line: &str| {
            let cell = |cell: &str| match parse_iso_millis(cell) {
                Some(at) if cell.contains('T') => (at - now_millis_for_test() + unit / 2)
                    .div_euclid(unit)
                    .to_string(),
                _ if cell.is_empty() => "-".into(),
                _ => cell.to_owned(),
            };
            line.split('|').map(cell).collect::<Vec<_>>().join(" ")
        };
        let rows = lines.by_ref().take(rows).map(line);
        rows.collect::<Vec<_>>().join("\n")
    };
    let counted = Preflight {
        transcripts: table(4, DAY),
        notices: table(6, DAY / 24),
        deadlines: table(4, DAY / 24),
        history: table(1, DAY / 24),
        late_returns: table(1, DAY),
    };
    assert_eq!(lines.next(), None);
    Ok(counted)
}

/// The schema before the release with the notice columns.
async fn before_the_notice_columns(pool: &PgPool) {
    sqlx::raw_sql(
        "DROP TRIGGER trg_ticket_transcript_keep_promise ON ticket_transcripts;
         DROP FUNCTION ticket_transcript_keep_promise();
         ALTER TABLE tickets DROP COLUMN transcript_notice,
           DROP COLUMN transcript_notice_receipt, DROP COLUMN protected_channel_id;
         ALTER TABLE ticket_transcripts DROP COLUMN notice_receipt;",
    )
    .execute(pool)
    .await
    .unwrap();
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

    // A guard that failed would leave this one. Cleanup never deletes it.
    send(&tickets, "no proof", TwoYears).await;
    drop_guards(db.pool()).await;
    old_release_close(db.pool(), "no proof", now - 900 * DAY)
        .await
        .unwrap();

    // Two years are 730 or 731 days, whatever day this test runs.
    let left = |days_ago| (TwoYears.deadline(now - days_ago * DAY) - now).div_euclid(DAY);
    let (ended, kept) = (left(800), left(95));
    let lines = |old: &str, new: &str, two: &str| {
        format!("previously_due {old}\nnewly_affected {new}\ntwo_years {two}\nundecided 1 1 - 0")
    };
    let two = format!("2 0 {ended} 1");
    let long_ago = lines("1 1 -11 1", "3 2 -5 1", &two);
    let recent = lines("3 2 -11 2", "1 1 80 0", &two);
    let transcripts = async |v12| preflight(&db, v12, "").await.unwrap().transcripts;
    assert_eq!(transcripts(100).await, long_ago);
    assert_eq!(transcripts(50).await, recent);

    for write in [
        "DELETE FROM public.ticket_transcripts;",
        "UPDATE public.tickets SET transcript_notice = NULL;",
    ] {
        let refused = preflight(&db, 50, write).await.unwrap_err();
        assert!(refused.contains("read-only transaction"), "{refused}");
    }
    assert_eq!(transcripts(50).await, recent);
    assert_eq!(tickets.purge_expired(now).await.unwrap(), 2 + 1);

    let after = lines("1 1 1 0", "1 1 80 0", &format!("1 0 {kept} 0"));
    assert_eq!(transcripts(50).await, after);

    // It also runs before the migration, when no notice is recorded.
    sqlx::query(
        "DELETE FROM ticket_transcripts WHERE ticket_id IN ('2 years, 95 days ago', 'no proof')",
    )
    .execute(db.pool())
    .await
    .unwrap();
    before_the_notice_columns(db.pool()).await;
    let before =
        "previously_due 1 1 1 0\nnewly_affected 1 1 80 0\ntwo_years 0 0 - 0\nundecided 0 0 - 0";
    assert_eq!(transcripts(50).await, before);
    db.close().await.unwrap();
}

/// An interrupted opening has no transcript. The preflight counts it all the same,
/// before and after the migration, until recovery settles it. A ticket an older release
/// opened has no receipt either, but nothing about it is left to settle.
#[tokio::test]
async fn the_preflight_counts_every_unresolved_notice_without_a_transcript() {
    let Some(db) = database().await else { return };
    let tickets = store(db.pool(), GUILD);
    let now = now_millis_for_test();
    let hour_ago = now - DAY / 24;
    before_the_notice_columns(db.pool()).await;
    old_release_open(db.pool(), "old-open", hour_ago).await;
    old_release_reserve(db.pool(), "old-interrupted", hour_ago).await;
    old_release_reserve(db.pool(), "old-in-progress", now).await;
    let old = "legacy_no_receipt 1 1 0 0\nlegacy_opening 2 2 2 1\nnot_sent 0 0 0 0\nunanswered 0 0 0 0\ndelivered 0 0 0 0\nundone 0 0 0 0";
    let before = preflight(&db, 50, "").await.unwrap();
    assert_eq!(before.notices, old);
    let none =
        "previously_due 0 0 - 0\nnewly_affected 0 0 - 0\ntwo_years 0 0 - 0\nundecided 0 0 - 0";
    assert_eq!(before.transcripts, none);

    let migration = include_str!("../migrations/0514_ticket_transcript_notice.sql");
    sqlx::raw_sql(migration).execute(db.pool()).await.unwrap();
    assert_eq!(preflight(&db, 50, "").await.unwrap(), before);

    for id in ["chosen", "no-answer", "arrived", "given-up"] {
        tickets.reserve(id, id, hour_ago, 0).await.unwrap();
        tickets.choose_notice(id, TwoYears).await.unwrap();
        if id != "chosen" {
            tickets.start_notice(id, id).await.unwrap();
        }
    }
    tickets.confirm_notice("arrived", RECEIPT).await.unwrap();
    tickets.queue_open_rollback("given-up", now).await.unwrap();
    open(&tickets, "saved", Some(TwoYears)).await;
    close(&tickets, "saved", now, said("hello")).await;
    let interrupted = "legacy_no_receipt 1 1 0 0\nlegacy_opening 2 2 2 1\nnot_sent 1 1 1 1\nunanswered 1 1 1 1\ndelivered 2 1 0 0\nundone 1 1 0 0";
    assert_eq!(preflight(&db, 50, "").await.unwrap().notices, interrupted);

    // What recovery does. It repeats a notice that may have arrived, and it drops an
    // opening that never got a channel.
    tickets.confirm_notice("no-answer", RECEIPT).await.unwrap();
    for id in ["chosen", "old-interrupted", "old-in-progress"] {
        assert!(tickets.abandon_creating(id).await.unwrap());
    }
    let settled = "legacy_no_receipt 1 1 0 0\nlegacy_opening 0 0 0 0\nnot_sent 0 0 0 0\nunanswered 0 0 0 0\ndelivered 3 2 0 0\nundone 1 1 0 0";
    assert_eq!(preflight(&db, 50, "").await.unwrap().notices, settled);
    db.close().await.unwrap();
}

/// At its last instant cleanup keeps a transcript, and one millisecond later it deletes it.
/// The preflight prints the deadline that was stored at the close, and it counts as overdue
/// only what cleanup deletes at that instant.
#[tokio::test]
async fn the_preflight_agrees_with_cleanup_at_every_deadline() {
    let Some(db) = database().await else { return };
    let tickets = store(db.pool(), GUILD);
    let mut wrong = Vec::new();
    for (notice, closed, deadline, last) in [
        (
            TwoYears,
            "2026-02-28T12:00:00.000Z",
            "2028-02-28T12:00:00.000Z",
            "2028-02-28T12:00:00.000Z",
        ),
        (
            TwoYears,
            "2028-02-28T23:59:59.999Z",
            "2030-02-28T23:59:59.999Z",
            "2030-02-28T23:59:59.999Z",
        ),
        (
            TwoYears,
            "2028-02-29T00:00:00.000Z",
            "2030-03-01T00:00:00.000Z",
            "2030-02-28T23:59:59.999Z",
        ),
        (
            TwoYears,
            "2028-02-29T12:00:00.000Z",
            "2030-03-01T00:00:00.000Z",
            "2030-02-28T23:59:59.999Z",
        ),
        (
            TwoYears,
            "2028-02-29T23:59:59.999Z",
            "2030-03-01T00:00:00.000Z",
            "2030-02-28T23:59:59.999Z",
        ),
        (
            TwoYears,
            "2028-03-01T00:00:00.000Z",
            "2030-03-01T00:00:00.000Z",
            "2030-03-01T00:00:00.000Z",
        ),
        (
            NinetyDays,
            "2028-02-29T12:00:00.000Z",
            "2028-05-29T12:00:00.000Z",
            "2028-05-29T11:59:59.999Z",
        ),
    ] {
        let id = format!("{}, {closed}", notice.period());
        open(&tickets, &id, Some(notice)).await;
        close(&tickets, &id, at(closed), said("hello")).await;
        let stored: String = sqlx::query_scalar("SELECT purge_after FROM ticket_transcripts")
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(stored, deadline);
        // Cleanup reads its clock in whole milliseconds. The database's is finer.
        let within = last.replace('Z', "999Z");
        let after = format_iso_millis(at(last) + 1);
        for (instant, cleanup, due) in [(last, last, 0), (&within, last, 0), (&after, &after, 1)] {
            let file = PREFLIGHT.replace("now()", &format!("timestamptz '{instant}'"));
            let printed = psql(&db, V12, &file).await.unwrap();
            let name = match notice {
                TwoYears => "two_years|1|",
                NinetyDays => "newly_affected|1|",
            };
            let line = printed.lines().find(|line| line.starts_with(name));
            let expected = format!("{name}0|{deadline}|{due}");
            if line != Some(&expected) {
                wrong.push(format!("at {instant}: {line:?}, expected {expected}"));
            }
            let deleted = tickets.purge_expired(at(cleanup)).await.unwrap();
            assert_eq!(deleted, due, "{id} at {instant}");
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
    db.close().await.unwrap();
}

/// What a server's return leaves in the queue once #3482 is in: a row without the server's
/// name that says whether the 72 hours had passed. The next retention run deletes it.
async fn come_back(pool: &PgPool, guild: &str) {
    let renamed = sqlx::query(
        "UPDATE retention_guild_purge_queue
         SET guild_id = CASE WHEN enqueued_at + interval '72 hours' < statement_timestamp()
             THEN 'returned:late:' ELSE 'returned:in-time:' END || gen_random_uuid()
         WHERE guild_id = $1",
    )
    .bind(guild)
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(renamed.rows_affected(), 1);
}

/// A server that came back has no deadline any more, whichever server it is. Only a return
/// after the 72 hours leaves something to report.
#[tokio::test]
async fn the_preflight_has_no_deadline_for_a_server_that_came_back() {
    let Some(db) = database().await else { return };
    let removed = async |guild: &str, hours_ago: i32| {
        handle_guild_delete(db.pool(), guild, None).await.unwrap();
        sqlx::query("UPDATE retention_guild_purge_queue SET enqueued_at = now() - make_interval(hours => $2) WHERE guild_id = $1")
            .bind(guild)
            .bind(hours_ago)
            .execute(db.pool())
            .await
            .unwrap();
    };
    let mut wrong = Vec::new();
    for migrated in [true, false] {
        if !migrated {
            before_the_notice_columns(db.pool()).await;
        }
        for (first, second) in [(GUILD, OTHER_GUILD), (OTHER_GUILD, GUILD)] {
            let mut expect = async |step: &str, purges: &str, late: &str| {
                let read = preflight(&db, 100, "").await.unwrap();
                let printed = (read.deadlines, read.late_returns);
                let deadlines = format!(
                    "member_deletions 0 - 0 -\nserver_purges {purges}\ntranscripts 0 - 0 -\nearliest {purges}"
                );
                let expected = (deadlines, late.to_owned());
                if printed != expected {
                    wrong.push(format!(
                        "0514 {migrated}, {first}, {step}: {printed:?}, expected {expected:?}"
                    ));
                }
            };
            removed(second, 10).await;
            removed(first, 71).await;
            expect("both wait", "2 1 0 1", "0").await;
            come_back(db.pool(), first).await;
            expect("back in time", "1 62 0 62", "0").await;
            removed(first, 73).await;
            expect("removed again and late", "2 -1 1 62", "0").await;
            come_back(db.pool(), first).await;
            expect("back late", "1 62 0 62", "1").await;
            come_back(db.pool(), second).await;
            expect("both back", "0 - 0 -", "1").await;
            sqlx::query("DELETE FROM retention_guild_purge_queue")
                .execute(db.pool())
                .await
                .unwrap();
            expect("after the next run", "0 - 0 -", "0").await;
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
    db.close().await.unwrap();
}

/// Every deadline that a rollback can break counts from its original request, removal or
/// close. Only finishing or cancelling the work clears one. Asking again does not move it.
#[tokio::test]
async fn the_preflight_gives_the_earliest_original_deadline() {
    let Some(db) = database().await else { return };
    let tickets = store(db.pool(), GUILD);
    let now = now_millis_for_test();
    let member = "666666666666666666";
    let deadlines = async || preflight(&db, 100, "").await.unwrap().deadlines;
    for (id, notice) in [("told-90", None), ("told-2y", Some(TwoYears))] {
        open(&tickets, id, notice).await;
        close(&tickets, id, now - 89 * DAY, said("hello")).await;
    }
    let request = async || request_user_deletion(db.pool(), GUILD, member).await;
    let removed = async || handle_guild_delete(db.pool(), OTHER_GUILD, None).await;
    request().await.unwrap();
    removed().await.unwrap();
    assert_eq!(
        deadlines().await,
        "member_deletions 1 72 0 72\nserver_purges 1 72 0 72\ntranscripts 1 24 0 24\nearliest 3 24 0 24"
    );

    sqlx::raw_sql(
        "UPDATE retention_deletion_requests SET requested_at = now() - interval '71 hours';
         UPDATE retention_guild_purge_queue SET enqueued_at = now() - interval '73 hours';",
    )
    .execute(db.pool())
    .await
    .unwrap();
    request().await.unwrap();
    removed().await.unwrap();
    assert_eq!(
        deadlines().await,
        "member_deletions 2 1 0 1\nserver_purges 1 -1 1 -\ntranscripts 1 24 0 24\nearliest 4 -1 1 1"
    );

    come_back(db.pool(), OTHER_GUILD).await;
    assert_eq!(
        deadlines().await,
        "member_deletions 2 1 0 1\nserver_purges 0 - 0 -\ntranscripts 1 24 0 24\nearliest 3 1 0 1"
    );
    run_retention(db.pool(), RetentionMode::Execute)
        .await
        .unwrap();
    assert_eq!(
        deadlines().await,
        "member_deletions 0 - 0 -\nserver_purges 0 - 0 -\ntranscripts 1 24 0 24\nearliest 1 24 0 24"
    );
    db.close().await.unwrap();
}

/// A review can accept a transcript that is overdue, and it stays there until a release deletes
/// it. An old build would break the next deadline too, so the same reading has to show that one,
/// for each kind and for all of them together. A deadline has passed at its own instant.
#[tokio::test]
async fn an_overdue_transcript_does_not_hide_the_next_deadline() {
    let Some(db) = database().await else { return };
    let tickets = store(db.pool(), GUILD);
    let reviewed = "2027-05-31T12:00:00.000Z";
    let next = "2027-06-01T12:01:00.000Z";
    let [first, second] = ["2027-06-01T14:00:00.000Z", "2027-06-01T15:00:00.000Z"];
    for (id, notice, ninety_days) in [
        ("reviewed", None, reviewed),
        ("next", Some(NinetyDays), next),
        ("told-2y", Some(TwoYears), "2027-06-01T12:00:30.000Z"),
    ] {
        open(&tickets, id, notice).await;
        close(&tickets, id, at(ninety_days) - 90 * DAY, said("hello")).await;
    }
    let mut wrong = Vec::new();
    let mut expect = async |step: &str, clock: &str, rows: [(i32, &str, i32, &str); 4]| {
        let file = PREFLIGHT.replace("now()", &format!("timestamptz '{clock}'"));
        let printed = psql(&db, V12, &file).await.unwrap();
        let names = [
            "member_deletions",
            "server_purges",
            "transcripts",
            "earliest",
        ];
        for (name, (pending, earliest, overdue, next)) in names.into_iter().zip(rows) {
            let line = printed
                .lines()
                .find(|line| line.starts_with(&format!("{name}|")));
            let expected = format!("{name}|{pending}|{earliest}|{overdue}|{next}");
            if line != Some(&expected) {
                wrong.push(format!("{step}: {line:?}, expected {expected}"));
            }
        }
        let as_of = format!("{}Z|", &clock[..23]);
        assert!(
            printed.lines().any(|line| line.starts_with(&as_of)),
            "{printed}"
        );
    };
    for (migrated, member, server) in [(true, first, second), (false, second, first)] {
        if !migrated {
            sqlx::query("DELETE FROM ticket_transcripts WHERE ticket_id = 'told-2y'")
                .execute(db.pool())
                .await
                .unwrap();
            before_the_notice_columns(db.pool()).await;
        }
        for (queue, deadline) in [
            (
                "retention_deletion_requests (request_id, guild_id, user_id, requested_at) VALUES ('synthetic', $1, $1,",
                member,
            ),
            (
                "retention_guild_purge_queue (guild_id, enqueued_at) VALUES ($1,",
                server,
            ),
        ] {
            let table = queue.split(' ').next().unwrap();
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DELETE FROM {table}")))
                .execute(db.pool())
                .await
                .unwrap();
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO {queue} $2::timestamptz - interval '72 hours')"
            )))
            .bind(OTHER_GUILD)
            .bind(deadline)
            .execute(db.pool())
            .await
            .unwrap();
        }
        for (step, clock, overdue, transcript, all) in [
            (
                "two hours before",
                "2027-06-01T10:01:00.000Z",
                1,
                next,
                next,
            ),
            ("a minute before", "2027-06-01T12:00:00.000Z", 1, next, next),
            (
                "the last microsecond",
                "2027-06-01T12:00:59.999999Z",
                1,
                next,
                next,
            ),
            ("the next deadline", next, 2, "", first),
            ("the first queue's deadline", first, 2, "", second),
            ("the last deadline", second, 2, "", ""),
        ] {
            let queue = |deadline| {
                if clock < deadline {
                    (1, deadline, 0, deadline)
                } else {
                    (1, deadline, 1, "")
                }
            };
            let (member, server) = (queue(member), queue(server));
            let transcripts = (2, reviewed, overdue, transcript);
            let together = (4, reviewed, overdue + member.2 + server.2, all);
            let step = format!("0514 {migrated}, {step}");
            expect(&step, clock, [member, server, transcripts, together]).await;
        }
    }
    sqlx::raw_sql(
        "DELETE FROM retention_deletion_requests; DELETE FROM retention_guild_purge_queue;
         DELETE FROM ticket_transcripts WHERE ticket_id = 'next';",
    )
    .execute(db.pool())
    .await
    .unwrap();
    let none = (0, "", 0, "");
    let left = (1, reviewed, 1, "");
    expect(
        "only the reviewed one is left",
        next,
        [none, none, left, left],
    )
    .await;
    sqlx::query("DELETE FROM ticket_transcripts")
        .execute(db.pool())
        .await
        .unwrap();
    expect("nothing is left", next, [none; 4]).await;
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
    db.close().await.unwrap();
}

/// Anyone who can edit the channel can make it public, rename it and clear its topic. The
/// ticket row still keeps history commands out, and the preflight reports a page that got in.
#[tokio::test]
async fn history_commands_refuse_a_two_year_ticket_whatever_changed_on_discord() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let Some(db) = database().await else { return };
    let tickets = store(db.pool(), GUILD);
    let [two_years, ninety_days, plain] = [
        "777777777777777771",
        "777777777777777772",
        "777777777777777773",
    ];
    open(&tickets, two_years, Some(TwoYears)).await;
    open(&tickets, ninety_days, None).await;

    // Every channel is public, called "general" and has no topic.
    let discord = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", discord.local_addr().unwrap());
    let served = tokio::spawn(async move {
        loop {
            let (mut stream, _) = discord.accept().await.unwrap();
            let mut request = vec![0; 4096];
            let read = stream.read(&mut request).await.unwrap();
            let request = String::from_utf8_lossy(&request[..read]).into_owned();
            let path = request.split([' ', '?']).nth(1).unwrap();
            let body = if path.ends_with("/roles") {
                format!(r#"[{{"id":"{GUILD}","permissions":"66560"}}]"#)
            } else if path.ends_with("/messages") {
                "[]".to_owned()
            } else {
                let id = path.rsplit('/').next().unwrap();
                format!(
                    r#"{{"id":"{id}","type":0,"guild_id":"{GUILD}","name":"general","permission_overwrites":[]}}"#
                )
            };
            let reply = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(reply.as_bytes()).await.unwrap();
        }
    });
    let rest = RestClient::with_proxy("synthetic".into(), Some(origin));
    let page = async |channel: &str| {
        let scope = HistoryChannel {
            guild: GUILD.parse().unwrap(),
            channel: channel.parse().unwrap(),
        };
        read_bounded_page(db.pool(), &rest, scope, None, 1).await
    };
    assert_eq!(page(plain).await.unwrap().len(), 0);
    for ticket in [two_years, ninety_days] {
        let refused = page(ticket).await.err().unwrap().to_string();
        assert!(refused.contains("channel is excluded"), "{refused}");
    }
    served.abort();

    let history = async || preflight(&db, 50, "").await.unwrap().history;
    assert_eq!(history().await, "0 0 -");
    for channel in [plain, two_years] {
        sqlx::query("INSERT INTO backfill_cursors (family, cursor) VALUES ('history-metadata:' || $1 || ':' || $2, '1')")
            .bind(GUILD)
            .bind(channel)
            .execute(db.pool())
            .await
            .unwrap();
    }
    assert_eq!(history().await, "0 1 0");
    db.close().await.unwrap();
}
