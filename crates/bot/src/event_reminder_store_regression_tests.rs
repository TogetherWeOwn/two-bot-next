//! Store-boundary acceptance: mutate independently BETWEEN selection and claim.
//! These tests reject stale-snapshot admission, per-event-only capacity locking,
//! expiring retained facts, and off-by-one admission at the lifetime guild cap.

#![cfg(test)]

use super::*;
use two_bot_core::event_reminder_store::{
    begin_event_reminder_delivery_with_clock, begin_host_event_write, due_event_reminders_before,
    has_pending_event_reminders_before, EVENT_REMINDER_LEAD_MS,
};

async fn required_fixture() -> TestDatabase {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test bootstrap required");
    TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("create migrated disposable database")
}

async fn candidate(pool: &PgPool, guild: &str) -> EventReminder {
    let mut due = due_event_reminders(pool, guild, T0)
        .await
        .expect("read due candidates");
    assert_eq!(due.len(), 1, "fixture must be selectable before mutation");
    due.remove(0)
}

async fn count_attempts(pool: &PgPool, guild: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM automation_audit_log
          WHERE guild_id = $1 AND action = 'rsvp.reminder_attempt'",
    )
    .bind(guild)
    .fetch_one(pool)
    .await
    .expect("count retained attempts")
}

// Each edit is made on an independent pool after fetching the original snapshot.
// No source-string checks: the actual store must reject the stale candidate and
// leave neither an attempt nor a result fact behind.
#[tokio::test]
async fn changed_event_or_eligible_set_is_rejected_at_direct_dispatch() {
    let Some(db) = fixture().await else { return };
    let writer = db
        .independent_pool()
        .await
        .expect("independent mirror/RSVP writer");
    let changes = [
        ("cancelled", "UPDATE scheduled_events SET status = 'cancelled' WHERE guild_id = $1 AND event_id = $2"),
        ("completed", "UPDATE scheduled_events SET status = 'completed' WHERE guild_id = $1 AND event_id = $2"),
        ("deleted", "DELETE FROM scheduled_events WHERE guild_id = $1 AND event_id = $2"),
        ("channel", "UPDATE scheduled_events SET channel_id = '1546451670500642222' WHERE guild_id = $1 AND event_id = $2"),
        ("start", "UPDATE scheduled_events SET starts_at = '2026-09-21T14:28:19.999Z' WHERE guild_id = $1 AND event_id = $2"),
        ("name", "UPDATE scheduled_events SET name = 'Changed event' WHERE guild_id = $1 AND event_id = $2"),
        ("eligible removed", "DELETE FROM event_rsvps WHERE guild_id = $1 AND event_id = $2 AND user_id = '1546451670500642888'"),
        ("eligible declined", "UPDATE event_rsvps SET status = 'declined' WHERE guild_id = $1 AND event_id = $2 AND user_id = '1546451670500642888'"),
        ("eligible replaced", "UPDATE event_rsvps SET user_id = '1546451670500642666' WHERE guild_id = $1 AND event_id = $2 AND user_id = '1546451670500642888'"),
        ("declined promoted", "UPDATE event_rsvps SET status = 'going' WHERE guild_id = $1 AND event_id = $2 AND user_id = '1546451670500642777'"),
        ("eligible added", "INSERT INTO event_rsvps (guild_id, event_id, user_id, status, responded_at) VALUES ($1, $2, '1546451670500642666', 'interested', '2026-09-21T00:00:00.000Z')"),
    ];
    for (label, statement) in changes {
        seed_one(db.pool()).await;
        rsvp(db.pool(), GUILD, E1, U2, RsvpStatus::Interested).await;
        rsvp(db.pool(), GUILD, E1, DECLINED, RsvpStatus::Declined).await;
        let selected = candidate(db.pool(), GUILD).await;
        let changed = sqlx::query(statement)
            .bind(GUILD)
            .bind(E1)
            .execute(&writer)
            .await
            .expect("independent fixture mutation");
        assert_eq!(changed.rows_affected(), 1, "mutation must apply: {label}");
        assert!(
            !begin_event_reminder_delivery(db.pool(), GUILD, &selected, T0)
                .await
                .expect("dispatch revalidation"),
            "stale candidate admitted after {label}"
        );
        assert!(
            audits(&writer, GUILD, E1).await.is_empty(),
            "rejection must leave no audit: {label}"
        );
        // Fixture RSVP reset, not deletion of retained replay evidence (none was
        // admitted). The event mirror is restored by the next seed call.
        sqlx::query("DELETE FROM event_rsvps WHERE guild_id = $1 AND event_id = $2")
            .bind(GUILD)
            .bind(E1)
            .execute(&writer)
            .await
            .expect("reset fixture RSVPs");
    }
    // Positive control proves the rejection loop wasn't a permanently false
    // stub or an empty/deleted fixture. Going -> Interested preserves eligibility.
    seed_one(db.pool()).await;
    let selected = candidate(db.pool(), GUILD).await;
    rsvp(&writer, GUILD, E1, U1, RsvpStatus::Interested).await;
    assert!(
        begin_event_reminder_delivery(db.pool(), GUILD, &selected, T0)
            .await
            .expect("unchanged eligible snapshot admitted")
    );
    assert_eq!(
        audits(&writer, GUILD, E1).await,
        [pending_attempt(GUILD, E1)]
    );
    assert!(
        !begin_event_reminder_delivery(db.pool(), GUILD, &selected, T0)
            .await
            .expect("duplicate reservation refused")
    );
    assert_eq!(
        audits(&writer, GUILD, E1).await,
        [pending_attempt(GUILD, E1)]
    );
    writer.close().await;
    db.close().await.expect("verified teardown");
}

#[tokio::test]
async fn dispatch_time_expiry_and_outside_window_are_rejected_without_audit() {
    let Some(db) = fixture().await else { return };
    seed_one(db.pool()).await;
    let selected = candidate(db.pool(), GUILD).await;
    for now in [T0 - 1, START, START + 1] {
        assert!(
            !begin_event_reminder_delivery(db.pool(), GUILD, &selected, now)
                .await
                .expect("dispatch-time check"),
            "outside window admitted at {now}"
        );
        assert!(audits(db.pool(), GUILD, E1).await.is_empty());
    }
    assert!(
        begin_event_reminder_delivery(db.pool(), GUILD, &selected, T0)
            .await
            .expect("unchanged in-window positive control")
    );
    assert_eq!(
        audits(db.pool(), GUILD, E1).await,
        [pending_attempt(GUILD, E1)]
    );
    db.close().await.expect("verified teardown");
}

async fn seed_retained_attempts(pool: &PgPool, guild: &str, count: i64) {
    sqlx::query(
        "INSERT INTO automation_audit_log
         (id, guild_id, actor_id, action, target_key, outcome, reason, created_at)
         SELECT 'event:reminder:' || $1 || ':retained:' || n::text, $1, NULL,
                'rsvp.reminder_attempt', 'retained:' || n::text, 'unknown',
                'delivery_pending', '2020-01-01T00:00:00Z'::timestamptz
           FROM generate_series(1::bigint, $2::bigint) n",
    )
    .bind(guild)
    .bind(count)
    .execute(pool)
    .await
    .expect("seed lifetime replay evidence");
    assert_eq!(count_attempts(pool, guild).await, count);
}

#[tokio::test]
async fn retained_lifetime_boundaries_9999_10000_10001_are_per_guild() {
    let Some(db) = fixture().await else { return };
    for (guild, retained, admitted) in [
        (GUILD, 9999, true),
        (OTHER_GUILD, 10000, false),
        ("9999", 10001, false),
    ] {
        seed_events(db.pool(), guild, &[event(E1, "Capacity")]).await;
        rsvp(db.pool(), guild, E1, U1, RsvpStatus::Going).await;
        seed_retained_attempts(db.pool(), guild, retained).await;
        // Results and other automations do not consume reminder-attempt capacity.
        sqlx::query(
            "INSERT INTO automation_audit_log (id, guild_id, actor_id, action, target_key, outcome, created_at)
             SELECT 'result:' || $1 || ':' || n::text, $1, NULL, 'rsvp.reminder', 'old', 'posted', now()
               FROM generate_series(1, 100) n",
        ).bind(guild).execute(db.pool()).await.expect("seed unrelated result facts");
        let selected = candidate(db.pool(), guild).await;
        assert_eq!(
            begin_event_reminder_delivery(db.pool(), guild, &selected, T0)
                .await
                .expect("capacity reservation"),
            admitted,
            "wrong admission at {retained} retained rows"
        );
        assert_eq!(
            count_attempts(db.pool(), guild).await,
            retained + i64::from(admitted)
        );
        let rows = audits(db.pool(), guild, E1).await;
        if admitted {
            assert_eq!(rows, [pending_attempt(guild, E1)]);
            // The 9,999 -> 10,000 transition consumes the last slot permanently.
            seed_events(
                db.pool(),
                guild,
                &[event(E1, "Capacity"), event(E2, "Next")],
            )
            .await;
            rsvp(db.pool(), guild, E2, U2, RsvpStatus::Interested).await;
            let next = candidate(db.pool(), guild).await;
            assert_eq!(next.event_id, E2);
            assert!(!begin_event_reminder_delivery(db.pool(), guild, &next, T0)
                .await
                .expect("full after last slot"));
            assert!(audits(db.pool(), guild, E2).await.is_empty());
            assert_eq!(count_attempts(db.pool(), guild).await, 10000);
        } else {
            assert!(rows.is_empty(), "full guild must leave no attempt/result");
        }
    }
    seed_events(db.pool(), "8888", &[event(E1, "Separate guild")]).await;
    rsvp(db.pool(), "8888", E1, U1, RsvpStatus::Going).await;
    let selected = candidate(db.pool(), "8888").await;
    assert!(
        begin_event_reminder_delivery(db.pool(), "8888", &selected, T0)
            .await
            .expect("another guild has its own budget")
    );
    assert_eq!(
        audits(db.pool(), "8888", E1).await,
        [pending_attempt("8888", E1)]
    );
    db.close().await.expect("verified teardown");
}

async fn wait_for_advisory_waiters(pool: &PgPool, wanted: i64) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity
                  WHERE datname = current_database() AND wait_event_type = 'Lock'
                    AND wait_event = 'advisory'",
            )
            .fetch_one(pool)
            .await
            .expect("observe synchronized database waiters");
            if waiting >= wanted {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("both reservations reached the contested admission boundary");
}

#[tokio::test]
async fn bounded_candidates_and_pending_probe_observe_boundaries_and_fences() {
    let db = required_fixture().await;
    let mut early = event(E1, "Early");
    early.starts_at = format_iso_ms(T0 + 1);
    let mut cutoff = event(E2, "Cutoff");
    cutoff.starts_at = format_iso_ms(T0 + 10);
    let mut beyond = event(E3, "Beyond");
    beyond.starts_at = format_iso_ms(T0 + EVENT_REMINDER_LEAD_MS + 1);
    seed_events(db.pool(), GUILD, &[early, cutoff, beyond]).await;
    for id in [E1, E2, E3] {
        rsvp(db.pool(), GUILD, id, U1, RsvpStatus::Going).await;
    }
    let read = |now, end| due_event_reminders_before(db.pool(), GUILD, now, end);
    assert!(read(T0, T0).await.expect("start equality").is_empty());
    let due = read(T0, T0 + 10).await.expect("inclusive cutoff");
    assert_eq!(
        due.iter().map(|e| e.event_id.as_str()).collect::<Vec<_>>(),
        [E1, E2]
    );
    let due = read(T0 + 1, u64::MAX).await.expect("lead cap");
    assert_eq!(
        due.iter().map(|e| e.event_id.as_str()).collect::<Vec<_>>(),
        [E2, E3]
    );
    let due = read(T0, u64::MAX).await.expect("lead cap excludes beyond");
    assert_eq!(
        due.iter().map(|e| e.event_id.as_str()).collect::<Vec<_>>(),
        [E1, E2]
    );
    assert!(begin_event_reminder_delivery(db.pool(), GUILD, &due[0], T0)
        .await
        .expect("reserve early event"));
    assert!(
        !has_pending_event_reminders_before(db.pool(), GUILD, T0, T0 + 1)
            .await
            .expect("fence excludes pending event")
    );
    assert!(read(T0, T0 + 1)
        .await
        .expect("fence excludes candidate")
        .is_empty());
    assert_eq!(
        audits(db.pool(), GUILD, E1).await,
        [pending_attempt(GUILD, E1)]
    );
    assert!(
        !begin_event_reminder_delivery_with_clock(db.pool(), GUILD, &due[0], &|| T0)
            .await
            .expect("immutable fence rejects duplicate")
    );
    assert_eq!(
        audits(db.pool(), GUILD, E1).await,
        [pending_attempt(GUILD, E1)]
    );

    assert!(begin_event_reminder_delivery(db.pool(), GUILD, &due[1], T0)
        .await
        .expect("reserve cutoff event"));
    assert!(read(T0, u64::MAX).await.expect("lead cap").is_empty());
    assert!(
        !has_pending_event_reminders_before(db.pool(), GUILD, T0, u64::MAX)
            .await
            .expect("pending probe respects lead cap")
    );
    assert!(
        has_pending_event_reminders_before(db.pool(), GUILD, T0 + 1, u64::MAX)
            .await
            .expect("event enters lead window")
    );

    let mut empty = event(E4, "Empty roster");
    empty.starts_at = format_iso_ms(T0 + 5);
    seed_events(db.pool(), OTHER_GUILD, &[empty]).await;
    assert!(
        has_pending_event_reminders_before(db.pool(), OTHER_GUILD, T0, T0 + 5)
            .await
            .expect("empty roster remains pending")
    );
    assert!(
        due_event_reminders_before(db.pool(), OTHER_GUILD, T0, T0 + 5)
            .await
            .expect("empty roster is not due")
            .is_empty()
    );
    assert!(
        !has_pending_event_reminders_before(db.pool(), OTHER_GUILD, T0 + 5, u64::MAX)
            .await
            .expect("start equality is not pending")
    );
    assert!(
        !has_pending_event_reminders_before(db.pool(), GUILD, T0, T0)
            .await
            .expect("empty interval")
    );
    db.close().await.expect("verified teardown");
}

#[tokio::test]
async fn clock_is_sampled_after_guild_lock_wait() {
    let db = required_fixture().await;
    seed_one(db.pool()).await;
    let selected = candidate(db.pool(), GUILD).await;
    let peer = db.independent_pool().await.expect("independent worker");
    let mut gate = db.pool().begin().await.expect("admission lock transaction");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('event_reminders:' || $1, 0))")
        .bind(GUILD)
        .execute(&mut *gate)
        .await
        .expect("hold guild lock");
    let clock = Arc::new(AtomicU64::new(T0));
    let sampled = Arc::new(AtomicU64::new(0));
    let worker = tokio::spawn({
        let pool = peer.clone();
        let clock = Arc::clone(&clock);
        let sampled = Arc::clone(&sampled);
        async move {
            begin_event_reminder_delivery_with_clock(&pool, GUILD, &selected, &|| {
                sampled.fetch_add(1, Ordering::SeqCst);
                clock.load(Ordering::SeqCst)
            })
            .await
        }
    });
    wait_for_advisory_waiters(db.pool(), 1).await;
    assert_eq!(
        sampled.load(Ordering::SeqCst),
        0,
        "clock must not run while locked"
    );
    clock.store(START, Ordering::SeqCst);
    gate.commit().await.expect("release guild lock");
    assert!(!tokio::time::timeout(Duration::from_secs(10), worker)
        .await
        .expect("worker completed")
        .expect("worker joined")
        .expect("admission"));
    assert_eq!(sampled.load(Ordering::SeqCst), 1);
    assert!(audits(db.pool(), GUILD, E1).await.is_empty());
    let fresh = candidate(db.pool(), GUILD).await;
    assert!(
        begin_event_reminder_delivery_with_clock(db.pool(), GUILD, &fresh, &|| T0)
            .await
            .expect("in-window positive control")
    );
    assert_eq!(
        audits(db.pool(), GUILD, E1).await,
        [pending_attempt(GUILD, E1)]
    );
    peer.close().await;
    db.close().await.expect("verified teardown");
}

// An INSERT trigger pauses the first reservation after its capacity predicate
// was evaluated, BEFORE it commits. A second event must wait on guild admission
// (not merely an event-specific lock). Removing serialization admits both from
// the same 9,999-row snapshot and makes the exact count assertion fail.
#[tokio::test]
async fn distinct_events_competing_for_final_guild_slot_are_serialized() {
    let Some(db) = fixture().await else { return };
    seed_events(db.pool(), GUILD, &[event(E1, "First"), event(E2, "Second")]).await;
    for id in [E1, E2] {
        rsvp(db.pool(), GUILD, id, U1, RsvpStatus::Going).await;
    }
    seed_retained_attempts(db.pool(), GUILD, 9999).await;
    let mut due = due_event_reminders(db.pool(), GUILD, T0)
        .await
        .expect("two competing candidates");
    assert_eq!(due.len(), 2);
    let second = due.pop().expect("second event");
    let first = due.pop().expect("first event");
    let peer1 = db.independent_pool().await.expect("first worker");
    let peer2 = db.independent_pool().await.expect("second worker");
    sqlx::raw_sql(
        "CREATE FUNCTION hold_reminder_insert() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN PERFORM pg_advisory_xact_lock(192837465::bigint); RETURN NEW; END $$;
         CREATE TRIGGER hold_reminder_insert BEFORE INSERT ON automation_audit_log
         FOR EACH ROW WHEN (NEW.action = 'rsvp.reminder_attempt' AND NEW.guild_id = '3333')
         EXECUTE FUNCTION hold_reminder_insert();",
    )
    .execute(db.pool())
    .await
    .expect("install disposable synchronization barrier");
    let mut gate = db.pool().acquire().await.expect("held barrier connection");
    sqlx::query("SELECT pg_advisory_lock(192837465::bigint)")
        .execute(&mut *gate)
        .await
        .expect("hold insert barrier");
    let task1 = tokio::spawn({
        let pool = peer1.clone();
        async move { begin_event_reminder_delivery(&pool, GUILD, &first, T0).await }
    });
    wait_for_advisory_waiters(db.pool(), 1).await;
    let task2 = tokio::spawn({
        let pool = peer2.clone();
        async move { begin_event_reminder_delivery(&pool, GUILD, &second, T0).await }
    });
    wait_for_advisory_waiters(db.pool(), 2).await;
    assert_eq!(
        count_attempts(db.pool(), GUILD).await,
        9999,
        "neither held reservation committed"
    );
    // Another guild must proceed while BOTH first-guild workers are blocked.
    seed_events(db.pool(), OTHER_GUILD, &[event(E3, "Independent")]).await;
    rsvp(db.pool(), OTHER_GUILD, E3, U3, RsvpStatus::Going).await;
    let independent = candidate(db.pool(), OTHER_GUILD).await;
    let other = tokio::time::timeout(
        Duration::from_secs(3),
        begin_event_reminder_delivery(db.pool(), OTHER_GUILD, &independent, T0),
    )
    .await
    .expect("guild budget cannot serialize every guild")
    .expect("other guild admission");
    assert!(other);
    sqlx::query("SELECT pg_advisory_unlock(192837465::bigint)")
        .execute(&mut *gate)
        .await
        .expect("release barrier");
    drop(gate);
    let (one, two) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(task1, task2)
    })
    .await
    .expect("workers finish after release");
    let one = one.expect("first worker joined").expect("first store call");
    let two = two
        .expect("second worker joined")
        .expect("second store call");
    assert_eq!(
        [one, two].into_iter().filter(|admitted| *admitted).count(),
        1,
        "exactly one final-slot winner"
    );
    assert_eq!(
        count_attempts(db.pool(), GUILD).await,
        10000,
        "guild must never over-admit"
    );
    assert_eq!(count_attempts(db.pool(), OTHER_GUILD).await, 1);
    let event_facts = [
        audits(db.pool(), GUILD, E1).await,
        audits(db.pool(), GUILD, E2).await,
    ];
    assert_eq!(event_facts.iter().map(Vec::len).sum::<usize>(), 1);
    assert!(event_facts
        .iter()
        .flatten()
        .all(|row| row.action == "rsvp.reminder_attempt"
            && row.actor_id.is_none()
            && row.outcome == "unknown"
            && row.reason.as_deref() == Some("delivery_pending")));
    peer1.close().await;
    peer2.close().await;
    db.close().await.expect("verified teardown");
}

#[tokio::test]
async fn scheduler_uses_the_guild_rule_and_keeps_the_default_for_other_guilds() {
    use two_bot_core::event_reminder_store::{configured_lead_minutes, set_lead_minutes};

    let db = required_fixture().await;
    let pool = db.pool();
    join_host(pool, GUILD, T0 - 1).await;
    let set_lead = async |minutes| {
        let mut tx = begin_host_event_write(pool, GUILD, U1, T0 as i64)
            .await
            .unwrap()
            .expect("admit current host");
        set_lead_minutes(&mut tx, minutes).await.unwrap();
        tx.commit().await.unwrap();
    };
    let mut later = event(E1, "Guild games");
    let start = T0 + 45 * 60_000;
    later.starts_at = format_iso_ms(start);
    for guild in [GUILD, OTHER_GUILD] {
        seed_events(pool, guild, std::slice::from_ref(&later)).await;
        rsvp(pool, guild, E1, U1, RsvpStatus::Going).await;
    }

    let mock = success_mock().await;
    let rest = executor(&mock);
    assert_eq!(configured_lead_minutes(pool, GUILD).await.unwrap(), 15);
    successful_tick(pool, &rest, GUILD, T0).await;
    set_lead(45).await;
    successful_tick(pool, &rest, GUILD, T0 - 1).await;
    successful_tick(pool, &rest, OTHER_GUILD, T0).await;
    assert!(posts(&mock).is_empty());

    let due = candidate(pool, GUILD).await;
    set_lead(15).await;
    assert!(!begin_event_reminder_delivery(pool, GUILD, &due, T0)
        .await
        .unwrap());
    set_lead(45).await;
    successful_tick(pool, &rest, GUILD, T0).await;
    assert_eq!(posts(&mock).len(), 1);
    let default_window = start - EVENT_REMINDER_LEAD_MS;
    successful_tick(pool, &rest, GUILD, default_window).await;
    assert_eq!(posts(&mock).len(), 1);
    successful_tick(pool, &rest, OTHER_GUILD, default_window).await;
    assert_eq!(posts(&mock).len(), 2);

    mock.shutdown().await;
    db.close().await.unwrap();
}

#[tokio::test]
async fn event_template_slots_are_isolated() {
    use two_bot_core::guild_event_tools::templates::{delete, load, save, Template};

    let db = required_fixture().await;
    let pool = db.pool();
    join_host(pool, GUILD, T0 - 1).await;
    join_host(pool, OTHER_GUILD, T0 - 1).await;
    let host_write = async |guild: &'static str| {
        begin_host_event_write(pool, guild, U1, T0 as i64)
            .await
            .unwrap()
            .expect("admit current host")
    };
    for title in ["Original", "Updated"] {
        let template = Template {
            title: title.into(),
            description: None,
        };
        let mut tx = host_write(GUILD).await;
        save(&mut tx, 1, template).await.unwrap();
        tx.commit().await.unwrap();
    }
    let updated = load(pool, GUILD, 1).await.unwrap().unwrap();
    assert_eq!(updated.title, "Updated");
    assert_eq!(load(pool, OTHER_GUILD, 1).await.unwrap(), None);
    for (guild, expected) in [(OTHER_GUILD, false), (GUILD, true)] {
        let mut tx = host_write(guild).await;
        assert_eq!(delete(&mut tx, 1).await.unwrap(), expected);
        tx.commit().await.unwrap();
    }
    assert_eq!(load(pool, GUILD, 1).await.unwrap(), None);
    db.close().await.unwrap();
}

async fn join_host(pool: &PgPool, guild: &str, joined_at: u64) {
    sqlx::query("INSERT INTO members (guild_id, member_id, joined_at) VALUES ($1, $2, $3::text::timestamptz)")
        .bind(guild)
        .bind(U1)
        .bind(format_iso_ms(joined_at))
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn host_event_writes_refuse_a_purge_and_an_old_membership() {
    use two_bot_core::website_store::upsert_host_event;

    let guild = "1546451670500643001";
    let db = required_fixture().await;
    let pool = db.pool();
    let host_write = async || {
        begin_host_event_write(pool, guild, U1, T0 as i64)
            .await
            .unwrap()
    };
    assert!(host_write().await.is_none());
    join_host(pool, guild, T0 - 1).await;
    sqlx::query("UPDATE members SET left_at = now() WHERE guild_id = $1 AND member_id = $2")
        .bind(guild)
        .bind(U1)
        .execute(pool)
        .await
        .unwrap();
    assert!(host_write().await.is_none());
    sqlx::query("UPDATE members SET left_at = NULL WHERE guild_id = $1 AND member_id = $2")
        .bind(guild)
        .bind(U1)
        .execute(pool)
        .await
        .unwrap();
    let mut tx = host_write().await.expect("admit current host");
    upsert_host_event(&mut tx, &format_iso_ms(T0), &event(E1, "Games"))
        .await
        .unwrap();
    let mut enqueue = pool.begin().await.unwrap();
    let lock_error =
        sqlx::query("LOCK TABLE retention_guild_purge_queue IN ROW EXCLUSIVE MODE NOWAIT")
            .execute(&mut *enqueue)
            .await
            .expect_err("admitted host write blocks a purge enqueue");
    assert_eq!(
        lock_error.as_database_error().unwrap().code().as_deref(),
        Some("55P03")
    );
    enqueue.rollback().await.unwrap();
    tx.commit().await.unwrap();
    let mirrored: String = sqlx::query_scalar(
        "SELECT name FROM scheduled_events WHERE guild_id = $1 AND event_id = $2",
    )
    .bind(guild)
    .bind(E1)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(mirrored, "Games");
    assert!(
        two_bot_cutover::retention::handle_guild_delete(pool, guild, None)
            .await
            .unwrap()
    );
    assert!(host_write().await.is_none());
    sqlx::query("DELETE FROM members WHERE guild_id = $1 AND member_id = $2")
        .bind(guild)
        .bind(U1)
        .execute(pool)
        .await
        .unwrap();
    assert!(two_bot_cutover::retention::cancel_guild_purge(pool, guild)
        .await
        .unwrap());
    assert!(host_write().await.is_none());
    join_host(pool, guild, T0 + 1).await;
    assert!(host_write().await.is_none());
    db.close().await.unwrap();
}
