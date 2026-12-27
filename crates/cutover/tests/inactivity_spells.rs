//! One `member_inactive` event per quiet spell, including when the member's
//! return is saved after the sweep that flagged them, or when they leave and
//! rejoin. Messages, joins and leaves go through the bot's own handlers and
//! gateway commit, which save Discord's time.
//! Synthetic members only.

use std::time::{Duration, Instant};

use sqlx::PgPool;
use two_bot_core::funnel::{format_iso_millis, parse_iso_millis};
use two_bot_core::gateway_funnel::GatewayFunnelBuffer;
use two_bot_core::gateway_session::GatewaySession;
use two_bot_core::inactivity_store::{GuildSweep, SweepBudget};
use two_bot_core::{ChannelClass, FunnelHandlers, JoinInput, MessageInput};
use two_bot_cutover::gateway_session::GatewaySessionStore;
use two_bot_cutover::reengagement::list_reengagement;
use two_bot_cutover::staging_migrate::MIGRATOR;
use two_bot_testsupport::TestDatabase;

const GUILD: u64 = 100_000_000_000_000_090;
const OTHER_GUILD: u64 = 100_000_000_000_000_091;
const MEMBER: u64 = 100_000_000_000_000_001;

const MINUTE: i64 = 60_000;
const DAY: i64 = 86_400_000;
/// Sent one minute before the day-15 sweep.
const RETURN: i64 = 15 * DAY - MINUTE;

/// `offset` milliseconds after noon on day 0.
fn at(offset: i64) -> String {
    format_iso_millis(parse_iso_millis("2026-01-15T12:00:00.000Z").unwrap() + offset)
}

async fn database() -> Option<TestDatabase> {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        eprintln!("skipping inactivity spell test: TWO_TEST_DATABASE_URL not set");
        return None;
    };
    Some(TestDatabase::create(&url, &MIGRATOR).await.unwrap())
}

/// One guild with one member, last active on day 0.
struct Guild<'a> {
    pool: &'a PgPool,
    id: String,
    handlers: FunnelHandlers<GatewayFunnelBuffer>,
    gateway: GatewaySessionStore,
    sequence: u64,
}

impl<'a> Guild<'a> {
    async fn new(pool: &'a PgPool, id: u64) -> Self {
        let mut guild = Self {
            pool,
            id: id.to_string(),
            handlers: FunnelHandlers::new(GatewayFunnelBuffer::default(), None, None),
            gateway: GatewaySessionStore::new(pool.clone(), id.to_string(), 0),
            sequence: 0,
        };
        guild.save_message(0).await;
        guild
    }

    /// Save a message now that was sent at `sent`.
    async fn save_message(&mut self, sent: i64) {
        self.handlers.on_message(MessageInput {
            guild_id: self.id.parse().unwrap(),
            member_id: MEMBER,
            is_bot: false,
            message_id: None,
            webhook_id: None,
            is_staff_automation: false,
            channel_id: 4444,
            channel_class: ChannelClass::Human,
            capture_only: false,
            occurred_at: Some(at(sent)),
            content_length: None,
            has_embed_or_attachment: false,
        });
        self.commit(sent).await;
    }

    async fn join(&mut self, joined: i64) {
        self.handlers.on_join(JoinInput {
            guild_id: self.id.parse().unwrap(),
            member_id: MEMBER,
            is_bot: false,
            source: "gateway".into(),
            occurred_at: Some(at(joined)),
            inviter_id: None,
            source_event_id: None,
        });
        self.commit(joined).await;
    }

    async fn leave(&mut self, left: i64) {
        let guild = self.id.parse().unwrap();
        self.handlers
            .on_leave(guild, MEMBER, Some(at(left)), Some(false));
        self.commit(left).await;
    }

    /// Save what the handlers recorded, as the gateway does.
    async fn commit(&mut self, now: i64) {
        self.sequence += 1;
        let session = GatewaySession {
            session_id: "fixture-session".into(),
            sequence: self.sequence,
            resume_url: "wss://gateway.discord.gg".into(),
            updated_at_ms: parse_iso_millis(&at(now)).unwrap(),
        };
        let batch = self.handlers.store().take_batch();
        self.gateway.commit_dispatch(&session, batch).await.unwrap();
    }

    /// The hourly job's sweep of this guild. Whether it flagged the member.
    async fn sweep(&self, now: i64, days: u64) -> bool {
        let now_ms = parse_iso_millis(&at(now)).unwrap();
        let budget = SweepBudget {
            max_pages: 1,
            deadline: Instant::now() + Duration::from_secs(20),
        };
        let mut sweep = GuildSweep::new(&self.id, now_ms, days);
        let (outcome, completed) = sweep.run_pass(self.pool, budget).await.unwrap();
        assert!(completed);
        !outcome.flagged.is_empty()
    }

    /// Sweep at noon every day. The days that flagged the member.
    async fn sweep_daily(&self, range: std::ops::RangeInclusive<i64>, days: u64) -> Vec<i64> {
        let mut flagged = Vec::new();
        for day in range {
            if self.sweep(day * DAY, days).await {
                flagged.push(day);
            }
        }
        flagged
    }

    /// Whether the staff list shows the member.
    async fn listed(&self, now: i64) -> bool {
        let rows = list_reengagement(self.pool, &self.id, &at(now), 14).await;
        !rows.unwrap().is_empty()
    }

    /// Stored inactivity events, and that the member's flag is the last one.
    async fn assert_events(&self, expected: &[(i64, u64)]) {
        let events: Vec<(String, String)> = sqlx::query_as(
            r#"SELECT to_char(occurred_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'), metadata
                 FROM events WHERE event_type = 'member_inactive' AND guild_id = $1 AND member_id = $2
                ORDER BY occurred_at"#,
        )
        .bind(&self.id)
        .bind(MEMBER.to_string())
        .fetch_all(self.pool)
        .await
        .unwrap();
        let expected: Vec<_> = expected
            .iter()
            .map(|(time, days)| (at(*time), format!("{{\"thresholdDays\":{days}}}")))
            .collect();
        assert_eq!(events, expected);
        let flag_is_last_event: bool = sqlx::query_scalar(
            "SELECT inactive_flagged_at = $2::timestamptz FROM members WHERE guild_id = $1",
        )
        .bind(&self.id)
        .bind(&expected.last().unwrap().0)
        .fetch_one(self.pool)
        .await
        .unwrap();
        assert!(flag_is_last_event);
    }
}

/// Daily sweeps and lists to day 60 around one return.
#[tokio::test]
async fn return_saved_after_the_sweep_is_flagged_once_more() {
    for (saved_before_sweep, flagged_days) in [(true, vec![29]), (false, vec![15, 29])] {
        let Some(database) = database().await else {
            return;
        };
        let mut guild = Guild::new(database.pool(), GUILD).await;
        let (mut flagged, mut listed) = (Vec::new(), Vec::new());
        for day in 1..=60 {
            if day == 15 && saved_before_sweep {
                guild.save_message(RETURN).await;
            }
            flagged.extend(guild.sweep_daily(day..=day, 14).await);
            if day == 15 && !saved_before_sweep {
                guild.save_message(RETURN).await;
            }
            if guild.listed(day * DAY).await {
                listed.push(day);
            }
        }
        assert_eq!(flagged, flagged_days, "saved before: {saved_before_sweep}");
        let events: Vec<_> = flagged_days.iter().map(|day| (day * DAY, 14)).collect();
        guild.assert_events(&events).await;
        assert_eq!(listed, (44..=60).collect::<Vec<_>>());
        database.close().await.unwrap();
    }
}

/// The new spell is flagged by the first sweep that finds it 14 days old, even
/// though the earlier flag is then still newer than the cutoff.
#[tokio::test]
async fn late_saved_return_is_flagged_by_the_first_eligible_sweep() {
    let Some(database) = database().await else {
        return;
    };
    let mut guild = Guild::new(database.pool(), GUILD).await;
    assert!(guild.sweep(15 * DAY, 14).await);
    guild.save_message(RETURN).await;
    assert!(!guild.sweep(15 * DAY + 1, 14).await);
    assert!(
        !guild.sweep(RETURN + 14 * DAY, 14).await,
        "not yet over 14 days"
    );
    let first = RETURN + 14 * DAY + 1;
    assert!(guild.sweep(first, 14).await);
    assert!(!guild.sweep(first + 1, 14).await);
    guild.assert_events(&[(15 * DAY, 14), (first, 14)]).await;
    assert!(!guild.listed(first + 14 * DAY).await, "recent flag");
    assert!(guild.listed(first + 14 * DAY + 1).await, "old flag");
    database.close().await.unwrap();
}

/// A flag keeps the cutoff it was recorded with when the threshold changes.
#[tokio::test]
async fn threshold_change_does_not_repeat_a_flag() {
    let Some(database) = database().await else {
        return;
    };
    let mut guild = Guild::new(database.pool(), GUILD).await;
    assert_eq!(guild.sweep_daily(1..=20, 14).await, [15]);
    assert!(guild.sweep_daily(21..=90, 30).await.is_empty(), "raised");
    assert!(guild.sweep_daily(91..=120, 7).await.is_empty(), "lowered");
    guild.assert_events(&[(15 * DAY, 14)]).await;
    guild.save_message(RETURN).await;
    assert_eq!(guild.sweep_daily(121..=180, 30).await, [121]);
    guild
        .assert_events(&[(15 * DAY, 14), (121 * DAY, 30)])
        .await;
    database.close().await.unwrap();
}

/// The same member and flag time in two guilds. A replay from before one
/// guild's cutoff changes nothing there; in the other guild it is a return.
#[tokio::test]
async fn replayed_message_is_judged_by_its_own_guilds_flag() {
    let Some(database) = database().await else {
        return;
    };
    let mut fortnight = Guild::new(database.pool(), GUILD).await;
    let mut month = Guild::new(database.pool(), OTHER_GUILD).await;
    assert!(fortnight.sweep(45 * DAY, 14).await);
    assert!(month.sweep(45 * DAY, 30).await);
    for guild in [&mut fortnight, &mut month] {
        guild.save_message(0).await;
    }
    assert!(fortnight.sweep_daily(46..=50, 14).await.is_empty());
    assert!(month.sweep_daily(46..=50, 30).await.is_empty());
    for guild in [&mut fortnight, &mut month] {
        guild.save_message(20 * DAY).await;
    }
    assert!(fortnight.sweep_daily(51..=100, 14).await.is_empty());
    assert_eq!(month.sweep_daily(51..=100, 30).await, [51]);
    fortnight.assert_events(&[(45 * DAY, 14)]).await;
    month.assert_events(&[(45 * DAY, 30), (51 * DAY, 30)]).await;
    database.close().await.unwrap();
}

/// Without a readable event the flag's cutoff is unknown. The sweep then never
/// repeats the flag, and only activity after the flag starts a new spell.
#[tokio::test]
async fn flag_without_a_readable_event_is_not_repeated() {
    let Some(database) = database().await else {
        return;
    };
    let mut guild = Guild::new(database.pool(), GUILD).await;
    assert!(guild.sweep(15 * DAY, 14).await);
    let flag = at(15 * DAY);
    for metadata in [
        None,
        Some(""),
        Some("not json"),
        Some("{}"),
        Some(r#"{"thresholdDays":null}"#),
        Some(r#"{"thresholdDays":-14}"#),
        Some(r#"{"thresholdDays":99999999999999999999}"#),
    ] {
        sqlx::query("UPDATE events SET metadata = $1 WHERE event_type = 'member_inactive'")
            .bind(metadata)
            .execute(database.pool())
            .await
            .unwrap();
        for now in [30 * DAY, 60 * DAY] {
            assert!(!guild.sweep(now, 14).await, "{metadata:?}");
        }
    }
    sqlx::query("DELETE FROM events WHERE event_type = 'member_inactive'")
        .execute(database.pool())
        .await
        .unwrap();
    assert!(guild.sweep_daily(16..=60, 14).await.is_empty());
    guild.save_message(RETURN).await;
    assert!(guild.sweep_daily(16..=60, 14).await.is_empty());
    let unchanged: bool =
        sqlx::query_scalar("SELECT inactive_flagged_at = $1::timestamptz FROM members")
            .bind(flag)
            .fetch_one(database.pool())
            .await
            .unwrap();
    assert!(unchanged);
    guild.save_message(61 * DAY).await;
    assert_eq!(guild.sweep_daily(61..=120, 14).await, [76]);
    guild.assert_events(&[(76 * DAY, 14)]).await;
    database.close().await.unwrap();
}

/// The member posts on day 0, leaves on day 20 and rejoins on day 40. The new
/// spell starts at the rejoin, so its flag is due after 14 days from there.
#[tokio::test]
async fn rejoined_member_gets_a_full_quiet_period() {
    let Some(database) = database().await else {
        return;
    };
    let mut guild = Guild::new(database.pool(), GUILD).await;
    let (mut flagged, mut listed) = (Vec::new(), Vec::new());
    for day in 1..=120 {
        match day {
            20 => guild.leave(day * DAY).await,
            40 => guild.join(day * DAY).await,
            90 => guild.save_message(day * DAY).await,
            _ => {}
        }
        if guild.listed(day * DAY).await {
            listed.push(day);
        }
        flagged.extend(guild.sweep_daily(day..=day, 14).await);
    }
    assert_eq!(flagged, [15, 55, 105]);
    guild
        .assert_events(&[(15 * DAY, 14), (55 * DAY, 14), (105 * DAY, 14)])
        .await;
    // Listed just before each flag, then again once that flag is 14 days old.
    let expected: Vec<i64> = [15, 55]
        .into_iter()
        .chain(70..=89)
        .chain([105, 120])
        .collect();
    assert_eq!(listed, expected);
    database.close().await.unwrap();
}

/// A member who joined once and never left is counted from their activity.
#[tokio::test]
async fn member_who_never_left_is_counted_from_their_activity() {
    let Some(database) = database().await else {
        return;
    };
    let mut guild = Guild::new(database.pool(), GUILD).await;
    guild.join(-5 * DAY).await;
    assert_eq!(guild.sweep_daily(1..=60, 14).await, [15]);
    guild.save_message(61 * DAY).await;
    assert_eq!(guild.sweep_daily(61..=120, 14).await, [76]);
    guild.assert_events(&[(15 * DAY, 14), (76 * DAY, 14)]).await;
    database.close().await.unwrap();
}

/// The sweep and the list both count from the rejoin to the millisecond, and
/// activity after the rejoin still counts from the activity.
#[tokio::test]
async fn rejoined_member_is_due_right_after_the_threshold() {
    let rejoin = 40 * DAY;
    for active in [None, Some(rejoin + 3 * DAY)] {
        let Some(database) = database().await else {
            return;
        };
        let mut guild = Guild::new(database.pool(), GUILD).await;
        guild.leave(20 * DAY).await;
        guild.join(rejoin).await;
        if let Some(sent) = active {
            guild.save_message(sent).await;
        }
        let due = active.unwrap_or(rejoin) + 14 * DAY;
        for now in [rejoin, due] {
            assert!(!guild.listed(now).await, "active: {active:?}");
            assert!(!guild.sweep(now, 14).await, "active: {active:?}");
        }
        assert!(guild.listed(due + 1).await, "active: {active:?}");
        assert!(guild.sweep(due + 1, 14).await, "active: {active:?}");
        guild.assert_events(&[(due + 1, 14)]).await;
        database.close().await.unwrap();
    }
}

/// The old sweep flagged a rejoined member on the day they came back. That flag
/// does not cover the spell that starts at the rejoin.
#[tokio::test]
async fn flag_from_the_day_of_the_rejoin_does_not_hide_the_new_spell() {
    let Some(database) = database().await else {
        return;
    };
    let mut guild = Guild::new(database.pool(), GUILD).await;
    guild.leave(20 * DAY).await;
    guild.join(40 * DAY).await;
    let early = 40 * DAY + MINUTE;
    sqlx::query(
        r#"WITH flag AS (
               INSERT INTO events (event_type, member_id, guild_id, occurred_at, source, metadata, idempotency_key)
               VALUES ('member_inactive', $2, $1, $3::timestamptz, 'job:inactivity',
                       '{"thresholdDays":14}', $1 || ':' || $2 || ':member_inactive:' || $3)
           )
           UPDATE members SET inactive_flagged_at = $3::timestamptz WHERE guild_id = $1 AND member_id = $2"#,
    )
    .bind(&guild.id)
    .bind(MEMBER.to_string())
    .bind(at(early))
    .execute(database.pool())
    .await
    .unwrap();
    assert_eq!(guild.sweep_daily(41..=100, 14).await, [55]);
    guild.assert_events(&[(early, 14), (55 * DAY, 14)]).await;
    database.close().await.unwrap();
}
