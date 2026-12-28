//! Store-boundary acceptance: mutate independently BETWEEN selection and claim.
//! These tests reject stale-snapshot admission, per-event-only capacity locking,
//! expiring retained facts, and off-by-one admission at the lifetime guild cap.
//! They also reject a missed or repeated reminder when an event moves.

#![cfg(test)]

use super::*;
use two_bot_core::event_reminder_store::{
    begin_host_event_write, give_back_event_reminder, EVENT_REMINDER_LEAD_MS,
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
        sqlx::query("DELETE FROM event_rsvps WHERE guild_id = $1 AND event_id = $2")
            .bind(GUILD)
            .bind(E1)
            .execute(&writer)
            .await
            .expect("reset fixture RSVPs");
    }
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

const WEEK: u64 = 7 * 86_400_000;

async fn move_event(pool: &PgPool, guild: &str, start: u64, now: u64) {
    let mut moved = event(E1, "Games night");
    moved.starts_at = format_iso_ms(start);
    assert!(replace_events(pool, guild, &format_iso_ms(now), &[moved])
        .await
        .expect("move the mirrored event")
        .is_none());
}

async fn count_starts(pool: &PgPool) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM automation_audit_log WHERE action = 'rsvp.reminder_start'",
    )
    .fetch_one(pool)
    .await
    .expect("count starts on record")
}

/// Every order of four moves and checks.
#[tokio::test]
async fn event_reminder_goes_out_before_each_start() {
    let db = required_fixture().await;
    let pool = db.pool();
    for order in 0..16_u64 {
        let guild = (1_546_451_670_500_660_000 + order).to_string();
        let (mut now, mut start, mut owed) = (T0, START, true);
        move_event(pool, &guild, start, now).await;
        rsvp(pool, &guild, E1, U1, RsvpStatus::Going).await;
        for step in 0..4 {
            if (order >> step) & 1 == 0 {
                now += 1_000;
                start += WEEK;
                owed = true;
                move_event(pool, &guild, start, now).await;
                continue;
            }
            now = start - 600_000;
            let mut sent = false;
            for due in due_event_reminders(pool, &guild, now).await.unwrap() {
                sent |= begin_event_reminder_delivery(pool, &guild, &due, now)
                    .await
                    .unwrap();
            }
            assert_eq!(sent, owed, "order {order:04b}, step {step}");
            owed = false;
        }
    }
    db.close().await.expect("verified teardown");
}

/// No claim here is followed by a post, as after a crash.
#[tokio::test]
async fn moved_event_admits_one_claim_per_start_and_never_reopens_an_old_one() {
    let db = required_fixture().await;
    let pool = db.pool();
    seed_one(pool).await;
    let first = candidate(pool, GUILD).await;
    assert!(begin_event_reminder_delivery(pool, GUILD, &first, T0)
        .await
        .unwrap());

    let next = START + WEEK;
    let mut now = next - 900_000;
    for start in [next, next + 300_000] {
        move_event(pool, GUILD, start, now).await;
        assert!(!begin_event_reminder_delivery(pool, GUILD, &first, now)
            .await
            .unwrap());
        let mut due = due_event_reminders(pool, GUILD, now).await.unwrap();
        let due = Arc::new(due.pop().expect("the new start is due"));
        let barrier = Arc::new(tokio::sync::Barrier::new(8));
        let mut claims = tokio::task::JoinSet::new();
        for _ in 0..8 {
            let peer = db.independent_pool().await.unwrap();
            let (due, barrier) = (due.clone(), barrier.clone());
            claims.spawn(async move {
                barrier.wait().await;
                begin_event_reminder_delivery(&peer, GUILD, &due, now)
                    .await
                    .unwrap()
            });
        }
        let won = claims.join_all().await.into_iter().filter(|won| *won);
        assert_eq!(won.count(), 1, "one winner for {start}");
        now += 300_000;
    }

    move_event(pool, GUILD, next, now).await;
    let due = due_event_reminders(pool, GUILD, now).await.unwrap();
    assert!(due.is_empty(), "moving back does not send again");
    assert_eq!(audits(pool, GUILD, E1).await, [pending_attempt(GUILD, E1)]);
    db.close().await.expect("verified teardown");
}

#[tokio::test]
async fn late_uncertain_result_neither_blocks_the_new_start_nor_retries_the_old() {
    let db = required_fixture().await;
    let pool = db.pool();
    seed_one(pool).await;
    let sent = ScriptedResponse::json(200, json!({"id": "9001"}));
    let (mock, gate) = MockRest::start_gated(vec![sent.clone().truncated_body()], sent).await;
    let first = tokio::spawn({
        let (pool, rest) = (db.independent_pool().await.unwrap(), executor(&mock));
        async move { tick(&pool, &rest, GUILD, || T0).await }
    });
    tokio::time::timeout(Duration::from_secs(10), gate.wait_for_request())
        .await
        .expect("the first reminder is on the wire");

    let rest = executor(&mock);
    let later = START + 300_000;
    move_event(pool, GUILD, later, T0 + 1).await;
    successful_tick(pool, &rest, GUILD, T0 + 2).await;
    assert_eq!(posts(&mock).len(), 1, "the new start is not due yet");
    successful_tick(pool, &rest, GUILD, later - 600_000).await;
    assert_eq!(posts(&mock).len(), 2, "one reminder for the new start");

    gate.release();
    first.await.expect("worker joined").expect("late result");
    successful_tick(pool, &rest, GUILD, later - 599_000).await;
    move_event(pool, GUILD, START, later - 598_000).await;
    successful_tick(pool, &rest, GUILD, later - 597_000).await;
    assert_eq!(posts(&mock).len(), 2, "no start is reminded twice");
    let mut outcomes: Vec<String> = audits(pool, GUILD, E1)
        .await
        .into_iter()
        .map(|row| row.outcome)
        .collect();
    outcomes.sort();
    assert_eq!(outcomes, ["delivery_uncertain", "posted", "unknown"]);
    mock.shutdown().await;
    db.close().await.expect("verified teardown");
}

/// A claim that is given back leaves nothing behind, and leaves an earlier start of the event
/// alone.
#[tokio::test]
async fn a_claim_given_back_can_be_claimed_again_and_an_earlier_start_cannot() {
    let db = required_fixture().await;
    let pool = db.pool();
    seed_one(pool).await;
    let first = candidate(pool, GUILD).await;
    for _ in 0..2 {
        assert!(begin_event_reminder_delivery(pool, GUILD, &first, T0)
            .await
            .unwrap());
        give_back_event_reminder(pool, GUILD, &first).await.unwrap();
        assert_eq!(
            (count_attempts(pool, GUILD).await, count_starts(pool).await),
            (0, 0)
        );
    }
    assert!(begin_event_reminder_delivery(pool, GUILD, &first, T0)
        .await
        .unwrap());

    move_event(pool, GUILD, START - 60_000, T0 + 1).await;
    let second = candidate(pool, GUILD).await;
    for _ in 0..2 {
        assert!(begin_event_reminder_delivery(pool, GUILD, &second, T0 + 1)
            .await
            .unwrap());
        give_back_event_reminder(pool, GUILD, &second)
            .await
            .unwrap();
        assert_eq!(
            (count_attempts(pool, GUILD).await, count_starts(pool).await),
            (1, 1)
        );
    }
    move_event(pool, GUILD, START, T0 + 2).await;
    assert!(!begin_event_reminder_delivery(pool, GUILD, &first, T0 + 2)
        .await
        .unwrap());
    db.close().await.expect("verified teardown");
}

#[tokio::test]
async fn attempt_without_its_start_on_record_blocks_every_start_for_two_hours() {
    let db = required_fixture().await;
    let pool = db.pool();
    seed_one(pool).await;
    let first = candidate(pool, GUILD).await;
    assert!(begin_event_reminder_delivery(pool, GUILD, &first, T0)
        .await
        .unwrap());
    move_event(pool, GUILD, START + 300_000, START - 600_000).await;
    let mut due = due_event_reminders(pool, GUILD, START - 600_000)
        .await
        .unwrap();
    let mut due = due.pop().expect("a start on record blocks no other");
    sqlx::query("DELETE FROM automation_audit_log WHERE action = 'rsvp.reminder_start'")
        .execute(pool)
        .await
        .expect("leave what an older version leaves");

    let two_hours = T0 + 120 * 60_000;
    for (now, owed) in [
        (START - 600_000, false),
        (two_hours - 1, false),
        (two_hours, true),
    ] {
        due.starts_at = format_iso_ms(now + 600_000);
        move_event(pool, GUILD, now + 600_000, now).await;
        let selected = due_event_reminders(pool, GUILD, now).await.unwrap();
        assert_eq!(selected.len(), usize::from(owed), "selection at {now}");
        assert_eq!(
            begin_event_reminder_delivery(pool, GUILD, &due, now)
                .await
                .unwrap(),
            owed,
            "admission at {now}"
        );
    }
    db.close().await.expect("verified teardown");
}

#[tokio::test]
async fn moved_events_do_not_displace_a_first_reminder_on_the_last_tick() {
    let db = required_fixture().await;
    let pool = db.pool();
    let mock = success_mock().await;
    let rest = executor(&mock);
    let mut events = [
        event(E1, "Heat A"),
        event(E2, "Heat B"),
        event(E3, "Finals"),
    ];
    let finals = START + 600_000;
    events[2].starts_at = format_iso_ms(finals);
    seed_events(pool, GUILD, &events).await;
    for id in [E1, E2, E3] {
        rsvp(pool, GUILD, id, U1, RsvpStatus::Going).await;
    }
    successful_tick(pool, &rest, GUILD, T0).await;
    assert_eq!(posts(&mock).len(), 2, "both heats were reminded");

    for heat in &mut events[..2] {
        heat.starts_at = format_iso_ms(finals);
    }
    assert!(replace_events(pool, GUILD, &format_iso_ms(T0 + 1), &events)
        .await
        .unwrap()
        .is_none());
    successful_tick(pool, &rest, GUILD, finals - 10_000).await;
    let sent = posts(&mock);
    let reminders = sent[2..]
        .iter()
        .filter(|post| post["content"].as_str().unwrap().contains("Finals"))
        .count();
    assert_eq!(
        reminders, 1,
        "Finals gets its first reminder before it starts"
    );
    mock.shutdown().await;
    db.close().await.expect("verified teardown");
}

#[tokio::test]
async fn moved_event_uses_no_second_slot_and_its_starts_are_deleted() {
    let db = required_fixture().await;
    let pool = db.pool();
    seed_one(pool).await;
    seed_retained_attempts(pool, GUILD, 9999).await;
    let mock = success_mock().await;
    let rest = executor(&mock);
    successful_tick(pool, &rest, GUILD, T0).await;
    assert_eq!(count_attempts(pool, GUILD).await, 10000);

    let mut moved = event(E1, "Games night");
    moved.starts_at = format_iso_ms(START + 300_000);
    let now = T0 + 300_000;
    let refused = event(E2, "No slot left");
    assert!(
        replace_events(pool, GUILD, &format_iso_ms(now), &[moved, refused])
            .await
            .unwrap()
            .is_none()
    );
    rsvp(pool, GUILD, E2, U1, RsvpStatus::Going).await;
    successful_tick(pool, &rest, GUILD, now).await;
    let sent = posts(&mock);
    assert_eq!(sent.len(), 2, "only the moved event is reminded");
    assert!(sent[1]["content"].as_str().unwrap().contains("Games night"));
    assert_eq!(count_attempts(pool, GUILD).await, 10000);

    let kept = 130 * 60_000;
    for (at, starts) in [(T0 + kept, 2), (T0 + kept + 1, 1), (now + kept + 1, 0)] {
        successful_tick(pool, &rest, GUILD, at).await;
        assert_eq!(count_starts(pool).await, starts, "starts on record at {at}");
    }
    assert_eq!(count_attempts(pool, GUILD).await, 10000);
    mock.shutdown().await;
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
    assert!(
        two_bot_cutover::retention::cancel_guild_purge(pool, guild, None)
            .await
            .unwrap()
    );
    assert!(host_write().await.is_none());
    join_host(pool, guild, T0 + 1).await;
    assert!(host_write().await.is_none());
    db.close().await.unwrap();
}
