//! Rules the bot breaks today, in code that talks to PostgreSQL. Each test states the correct rule
//! and fails. A fix makes it pass, and it then belongs in `holds_db.rs`.

mod db;

use db::{iso, Db};
use invariants_3463::{ensure, every_sequence};
use time::{Duration, OffsetDateTime};

/// 2026-01-15T12:00:00Z
const NOON: i64 = 1_768_478_400;

/// "Reminders start N minutes before each event" (`guild_event_tools.rs`). One event keeps its id
/// when a host moves it, and a weekly event keeps one id for every week.
#[test]
fn event_reminder_goes_out_before_each_start() {
    use two_bot_core::event_reminder_store::*;
    use two_bot_core::rsvp::{RsvpRecord, RsvpStatus};
    use two_bot_core::rsvp_store::put_rsvp;
    use two_bot_core::scheduled_events::{EventStatus, ScheduledEvent};
    use two_bot_core::website_store::replace_events;

    #[derive(Clone, Copy, Debug)]
    enum Op {
        MoveToNextWeek,
        WaitUntilTenMinutesBefore,
    }
    let db = Db::open();
    let mirror = |guild: &str, start: i64, observed: i64| {
        let event = ScheduledEvent {
            id: "500000000000000001".into(),
            name: "Squad night".into(),
            starts_at: iso(start * 1_000),
            ends_at: None,
            channel_id: Some("200000000000000001".into()),
            description: None,
            status: EventStatus::Scheduled,
        };
        db.run(replace_events(
            db.pool(),
            guild,
            &iso(observed * 1_000),
            &[event],
        ))
        .expect("a mirror");
    };
    let start = || {
        let guild = db.new_guild("scheduled_events");
        mirror(&guild, NOON + 3_600, NOON);
        let going = RsvpRecord {
            guild_id: guild.clone(),
            event_id: "500000000000000001".into(),
            user_id: "400000000000000001".into(),
            status: RsvpStatus::Going,
            responded_at: iso(NOON * 1_000),
        };
        db.run(put_rsvp(db.pool(), &going)).expect("a response");
        (guild, NOON, NOON + 3_600, false)
    };
    let ops = [Op::MoveToNextWeek, Op::WaitUntilTenMinutesBefore];
    every_sequence(4, &ops, start, |(guild, now, starts, reminded), op| {
        match op {
            Op::MoveToNextWeek => {
                *now += 1;
                *starts += 604_800;
                *reminded = false;
                mirror(guild, *starts, *now);
            }
            Op::WaitUntilTenMinutesBefore => {
                *now = *starts - 600;
                let clock = (*now * 1_000) as u64;
                let due = db
                    .run(due_event_reminders(db.pool(), guild, clock))
                    .expect("a read");
                let mut sent = false;
                for event in &due {
                    sent |= db
                        .run(begin_event_reminder_delivery(
                            db.pool(),
                            guild,
                            event,
                            clock,
                        ))
                        .expect("a send");
                }
                let owed = !std::mem::replace(reminded, true);
                ensure(sent == owed, || {
                    format!(
                        "start {}: reminder sent {sent}, owed {owed}",
                        iso(*starts * 1_000)
                    )
                })?;
            }
        }
        Ok(())
    })
    .unwrap_or_else(|broken| panic!("{broken}"));
}

/// `/giveaway extend` answers "Giveaway extended." with the new end time.
#[test]
fn extended_giveaway_is_not_drawn_before_its_new_end() {
    use two_bot_core::giveaway::{draw_seed, eligible_hash, mint_draw_nonce};
    use two_bot_core::giveaway_store::*;

    #[derive(Clone, Copy, Debug)]
    enum Op {
        ClaimForDraw,
        Extend,
        Draw,
    }
    let db = Db::open();
    let now = OffsetDateTime::from_unix_timestamp(NOON).expect("a time");
    let start = || {
        let guild = db.new_guild("giveaways");
        let giveaway = NewGiveaway {
            guild_id: guild.clone(),
            id: "gift".into(),
            prize: "Game key".into(),
            channel_id: "200000000000000001".into(),
            message_id: "200000000000000002".into(),
            created_by: "300000000000000001".into(),
            winners_count: 1,
            ends_at: now,
            requirements_json: serde_json::json!({"roles": [], "min_account_age_days": 0}),
            max_entries: 500,
            draw_nonce: mint_draw_nonce(),
            created_at: now - Duration::hours(1),
        };
        db.run(create_giveaway(db.pool(), &giveaway))
            .expect("a giveaway");
        (guild, None::<OffsetDateTime>)
    };
    let ops = [Op::ClaimForDraw, Op::Extend, Op::Draw];
    every_sequence(4, &ops, start, |(guild, promised), op| {
        match op {
            Op::ClaimForDraw => {
                let stale = now - Duration::minutes(10);
                db.run(claim_due_giveaway(db.pool(), guild, now, stale, "mine"))
                    .expect("a claim");
            }
            Op::Extend => {
                let end = db
                    .run(extend_giveaway(db.pool(), guild, "gift", 3_600, now))
                    .expect("an answer");
                *promised = end.or(*promised);
            }
            Op::Draw => {
                let draw = NewDraw {
                    guild_id: guild.clone(),
                    giveaway_id: "gift".into(),
                    draw_no: 0,
                    drawn_at: now,
                    eligible_count: 0,
                    eligible_hash: eligible_hash(&[]),
                    seed: draw_seed(&mint_draw_nonce(), 0).expect("a seed"),
                    winner_ids: serde_json::json!([]),
                    reroll_kind: None,
                };
                let drawn = db
                    .run(complete_draw(db.pool(), &draw, "mine", now))
                    .expect("an answer")
                    .is_some();
                ensure(!drawn || promised.is_none_or(|end| end <= now), || {
                    format!("drawn at {now}, promised to stay open until {promised:?}")
                })?;
            }
        }
        Ok(())
    })
    .unwrap_or_else(|broken| panic!("{broken}"));
}

/// The scheduler looks every 15 seconds, so each run starts a little late. A daily post should not
/// move later every day.
#[test]
fn daily_post_keeps_its_time_of_day() {
    use two_bot_core::scheduled_store::*;
    let db = Db::open();
    let guild = db.new_guild("scheduled_messages");
    let id = format!("post-{guild}");
    let post = ScheduledWrite {
        id: id.clone(),
        guild_id: guild.clone(),
        channel_id: "200000000000000001".into(),
        body: "Good morning".into(),
        next_run_at: iso(NOON * 1_000),
        interval_seconds: Some(86_400),
        enabled: true,
        created_by: "300000000000000001".into(),
        created_at: iso(NOON * 1_000),
        updated_by: "300000000000000001".into(),
        updated_at: iso(NOON * 1_000),
    };
    db.run(put_scheduled(db.pool(), &post)).expect("a schedule");
    let mut due = NOON * 1_000;
    let mut starts = Vec::new();
    for _ in 0..3 {
        let ran = due + 10_000;
        let lease = iso(ran + 300_000);
        let claimed = db
            .run(claim_due(
                db.pool(),
                &guild,
                &iso(ran),
                "mine",
                &lease,
                &format!("n{ran}"),
            ))
            .expect("a claim");
        assert_eq!(claimed.len(), 1);
        let next = db
            .run(complete_run(
                db.pool(),
                &guild,
                &id,
                &iso(ran),
                Some("1"),
                "mine",
            ))
            .expect("an answer")
            .expect("the run is recorded");
        due = two_bot_core::funnel::parse_iso_millis(&next.next_run_at).expect("a time");
        starts.push(next.next_run_at);
    }
    assert!(
        starts.iter().all(|start| start.ends_with("T12:00:00.000Z")),
        "a daily 12:00:00 post that runs 10 s late each day moves to {starts:?}"
    );
}

/// "a re-run never double-flags the same quiet spell" (`inactivity.rs`)
#[test]
fn quiet_member_is_flagged_once_per_quiet_spell() {
    use two_bot_core::inactivity_store::run_sweep;
    let db = Db::open();
    let guild = db.new_guild("members");
    db.run(
        sqlx::query(
            "INSERT INTO members (guild_id, member_id, joined_at, last_active_at)
             VALUES ($1, '400000000000000001', $2::text::timestamptz, $2::text::timestamptz)",
        )
        .bind(&guild)
        .bind(iso(NOON * 1_000))
        .execute(db.pool()),
    )
    .expect("a member");
    let flagged: Vec<i64> = (1..=60)
        .filter(|day| {
            let now = iso((NOON + day * 86_400) * 1_000);
            !db.run(run_sweep(db.pool(), &now, 14))
                .expect("a sweep")
                .flagged
                .is_empty()
        })
        .collect();
    assert_eq!(
        flagged.len(),
        1,
        "one quiet spell was flagged on days {flagged:?}"
    );
}
