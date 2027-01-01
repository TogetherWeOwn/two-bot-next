//! Hermetic due-queue ordering acceptance for the scheduled-message ticker
//! (parity §4 15 s `next_run_at` queue, §8 legacy `claimDueScheduled` /
//! `markScheduledRun`). Pins the public pure API in `two_bot_core::scheduled`
//! only: no database, clock or Discord. `Queue` is a test model of the store's
//! SQL predicates (`enabled AND next_run_at <= now ORDER BY next_run_at, id`
//! over TEXT ISO timestamps); every timestamp it compares comes from
//! `format_iso_ms`.

use two_bot_core::scheduled::{
    advance_next_run_iso, advance_next_run_ms, clamp_retry_delay_ms, format_iso_ms, lease_until_ms,
    no_unique_match_text, parse_iso_ms, post_failure_retryable, resolve_scheduled_id,
    schedule_list_line, schedule_list_text, IdResolution, CLAIM_LEASE_MS, SCHEDULER_TICK_MS,
    TICKER_BATCH_LIMIT,
};

/// 2026-01-01T00:00:00.000Z.
const T0: u64 = 1_767_225_600_000;
const HOUR_MS: u64 = 3_600_000;

#[derive(Debug, Clone)]
struct Row {
    id: String,
    next_run_at: String,
    slot_at: Option<String>,
    interval_seconds: Option<i64>,
    enabled: bool,
}

/// How a claimed occurrence's post ended.
#[derive(Debug, Clone, Copy)]
enum Post {
    Ok,
    Failed {
        status: Option<u16>,
        retry_after_ms: Option<u64>,
    },
}

#[derive(Debug, Default)]
struct Queue {
    rows: Vec<Row>,
}

impl Queue {
    fn put(&mut self, id: &str, next_run_at_ms: u64, interval_seconds: Option<i64>) {
        self.rows.push(Row {
            id: id.to_owned(),
            next_run_at: format_iso_ms(next_run_at_ms),
            slot_at: None,
            interval_seconds,
            enabled: true,
        });
    }

    fn row(&self, id: &str) -> &Row {
        self.rows.iter().find(|r| r.id == id).expect("row exists")
    }

    fn row_mut(&mut self, id: &str) -> &mut Row {
        self.rows
            .iter_mut()
            .find(|r| r.id == id)
            .expect("row exists")
    }

    /// `list_scheduled`: `ORDER BY next_run_at` on the TEXT column.
    fn list(&self) -> Vec<&Row> {
        let mut rows: Vec<&Row> = self.rows.iter().collect();
        rows.sort_by(|a, b| a.next_run_at.as_str().cmp(b.next_run_at.as_str()));
        rows
    }

    fn is_due(&self, id: &str, now_ms: u64) -> bool {
        let row = self.row(id);
        row.enabled && row.next_run_at <= format_iso_ms(now_ms)
    }

    /// `claim_due`: lease the earliest due row (`next_run_at, id`) by
    /// parking it at the lease horizon, keeping its scheduled time.
    fn claim(&mut self, now_ms: u64) -> Option<String> {
        let now = format_iso_ms(now_ms);
        let id = self
            .rows
            .iter()
            .filter(|r| r.enabled && r.next_run_at <= now)
            .min_by(|a, b| (&a.next_run_at, &a.id).cmp(&(&b.next_run_at, &b.id)))?
            .id
            .clone();
        let row = self.row_mut(&id);
        row.slot_at.get_or_insert(row.next_run_at.clone());
        row.next_run_at = format_iso_ms(lease_until_ms(now_ms));
        Some(id)
    }

    /// `complete_run`: recurring rows return to their scheduled times,
    /// one-shots disable.
    fn complete(&mut self, id: &str, ran_at_ms: u64) {
        let row = self.row_mut(id);
        let slot = row.slot_at.take().expect("only a claimed row completes");
        match row.interval_seconds {
            Some(interval) => {
                row.next_run_at = advance_next_run_iso(&slot, &format_iso_ms(ran_at_ms), interval)
                    .expect("writer-shaped run instant parses");
            }
            None => row.enabled = false,
        }
    }

    /// `retry_scheduled` for a retryable failure; a permanent failure
    /// advances/disables like a run so a dead row cannot wedge the queue.
    fn fail(&mut self, id: &str, now_ms: u64, status: Option<u16>, retry_after_ms: Option<u64>) {
        if post_failure_retryable(status) {
            let retry_at_ms = now_ms.saturating_add(clamp_retry_delay_ms(retry_after_ms));
            self.row_mut(id).next_run_at = format_iso_ms(retry_at_ms);
        } else {
            self.complete(id, now_ms);
        }
    }

    /// One ticker pass: claim and post up to `TICKER_BATCH_LIMIT` occurrences.
    fn tick(&mut self, now_ms: u64, mut post: impl FnMut(&str) -> Post) -> Vec<String> {
        let mut posted = Vec::new();
        for _ in 0..TICKER_BATCH_LIMIT {
            let Some(id) = self.claim(now_ms) else {
                break;
            };
            match post(&id) {
                Post::Ok => {
                    self.complete(&id, now_ms);
                    posted.push(id);
                }
                Post::Failed {
                    status,
                    retry_after_ms,
                } => self.fail(&id, now_ms, status, retry_after_ms),
            }
        }
        posted
    }
}

fn ok(_: &str) -> Post {
    Post::Ok
}

#[test]
fn schedule_list_rows_order_by_next_run_at_ascending() {
    let instants = [
        ("e", T0 + HOUR_MS),
        ("a", T0 + 1_000),
        ("d", T0 - 1),
        ("b", T0 + 999),
        ("f", T0 + 59_999),
        ("c", 1_709_164_800_000),
        ("g", 4_102_444_800_000),
        ("h", T0),
    ];
    let mut queue = Queue::default();
    for (id, ms) in instants {
        queue.put(id, ms, Some(3_600));
    }

    let listed = queue.list();
    let listed_ms: Vec<u64> = listed
        .iter()
        .map(|r| parse_iso_ms(&r.next_run_at).expect("writer shape parses"))
        .collect();
    let mut expected_ms: Vec<u64> = instants.iter().map(|(_, ms)| *ms).collect();
    expected_ms.sort_unstable();
    assert_eq!(
        listed_ms, expected_ms,
        "lexicographic TEXT order must equal instant order"
    );
    assert!(listed.iter().all(|r| r.next_run_at.len() == 24));

    let ids: Vec<&str> = listed.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, ["c", "d", "h", "b", "a", "f", "e", "g"]);

    let lines: Vec<String> = listed
        .iter()
        .map(|r| {
            schedule_list_line(
                &r.id,
                "chan1",
                &r.next_run_at,
                r.interval_seconds,
                r.enabled,
            )
        })
        .collect();
    let text = schedule_list_text(&lines);
    let rendered: Vec<&str> = text.lines().collect();
    assert_eq!(rendered.len(), ids.len());
    for (line, id) in rendered.iter().zip(&ids) {
        assert!(line.starts_with(&format!("`{id}` ")), "{line}");
    }
    assert_eq!(schedule_list_text(&[]), "Nothing scheduled.");
}

#[test]
fn tick_claims_earliest_due_first_ties_by_id_and_caps_at_batch_limit() {
    let mut queue = Queue::default();
    for n in (0..12u64).rev() {
        queue.put(&format!("r{n:02}"), T0 - 12_000 + n * 1_000, None);
    }
    queue.put("tie", T0 - 12_000, None);
    queue.put("future", T0 + 1, None);

    let first = queue.tick(T0, ok);
    assert_eq!(first.len() as i64, TICKER_BATCH_LIMIT);
    assert_eq!(
        first,
        ["r00", "tie", "r01", "r02", "r03", "r04", "r05", "r06", "r07", "r08"]
    );
    let second = queue.tick(T0 + SCHEDULER_TICK_MS, ok);
    assert_eq!(second, ["r09", "r10", "r11", "future"]);
    assert!(queue.tick(T0 + 2 * SCHEDULER_TICK_MS, ok).is_empty());
}

/// #3543: a late run must not move later posts, and an outage must not cause a
/// burst. The bot comes back in every minute of an hour, after 5 missed posts.
#[test]
fn late_recurring_row_posts_once_and_returns_to_its_scheduled_time() {
    for minute in 0..60 {
        let mut queue = Queue::default();
        queue.put("hourly", T0, Some(3_600));
        let resume = T0 + 5 * HOUR_MS + minute * 60_000;
        let mut posts = Vec::new();
        for tick in 0..3 * HOUR_MS / SCHEDULER_TICK_MS {
            let now = resume + tick * SCHEDULER_TICK_MS;
            posts.extend(queue.tick(now, ok).iter().map(|_| now));
        }
        let expected = if (1..30).contains(&minute) { 4 } else { 3 };
        assert_eq!(posts.len(), expected, "minute {minute}: {posts:?}");
        assert_eq!(posts[0], resume, "the missed post goes out once, late");
        assert!(
            posts[1..]
                .iter()
                .all(|at| (at - T0).is_multiple_of(HOUR_MS)),
            "minute {minute}: later posts are on the hour: {posts:?}"
        );
        assert!(
            posts.windows(2).all(|p| p[1] - p[0] > HOUR_MS / 2),
            "minute {minute}: no two posts close together: {posts:?}"
        );
    }
}

#[test]
fn next_run_keeps_the_scheduled_time_at_every_lateness() {
    for interval in [60, 3_600, 86_400, 31_536_000] {
        let interval_ms = interval as u64 * 1_000;
        for step in 0..=400 {
            let ran = T0 + step * interval_ms / 100;
            let next = advance_next_run_ms(T0, ran, interval).expect("valid interval");
            assert_eq!((next - T0) % interval_ms, 0, "{interval} s, step {step}");
            let gap = next - ran;
            assert!(gap > interval_ms / 2 && gap <= interval_ms * 3 / 2);
        }
    }
    assert_eq!(
        advance_next_run_ms(T0, T0 - 5_000, 60),
        Some(T0 + 60_000),
        "a clock that stepped back still moves on"
    );
    assert_eq!(advance_next_run_ms(0, u64::MAX, 60), Some(u64::MAX));
    assert_eq!(advance_next_run_ms(T0, T0 + 30_000, 60), Some(T0 + 120_000));
    for invalid in [i64::MIN, -1, 0, 59, 31_536_001, i64::MAX] {
        assert_eq!(advance_next_run_ms(T0, T0, invalid), None);
    }
    assert_eq!(
        advance_next_run_iso("not a time", &format_iso_ms(T0), 60),
        Some(format_iso_ms(T0 + 60_000)),
        "a hand-edited slot counts from the run"
    );
    assert_eq!(
        advance_next_run_iso(&format_iso_ms(T0), "not a time", 60),
        None
    );
}

#[test]
fn one_shot_disables_after_its_run() {
    let mut queue = Queue::default();
    queue.put("once", T0, None);
    assert_eq!(queue.tick(T0, ok), ["once"]);
    assert!(!queue.row("once").enabled);
    assert!(queue.tick(T0 + 365 * 24 * HOUR_MS, ok).is_empty());
}

#[test]
fn claimed_row_is_parked_past_the_horizon_so_a_restart_sees_it_not_due() {
    let horizon = lease_until_ms(T0) - T0;
    assert_eq!(horizon, CLAIM_LEASE_MS);
    assert!(
        horizon > SCHEDULER_TICK_MS,
        "a lease must outlive at least one restarted tick"
    );
    assert_eq!(lease_until_ms(u64::MAX), u64::MAX, "saturates, never wraps");

    let mut queue = Queue::default();
    queue.put("crashed", T0 - 2, Some(3_600));
    queue.put("other", T0 - 1, Some(3_600));

    assert_eq!(queue.claim(T0).as_deref(), Some("crashed"));
    assert_eq!(
        queue.row("crashed").next_run_at,
        format_iso_ms(T0 + CLAIM_LEASE_MS)
    );

    let mut b_posts = Vec::new();
    let mut now = T0 + SCHEDULER_TICK_MS;
    while now < T0 + CLAIM_LEASE_MS {
        assert!(!queue.is_due("crashed", now), "parked row due at {now}");
        b_posts.extend(queue.tick(now, ok));
        now += SCHEDULER_TICK_MS;
    }
    assert_eq!(b_posts, ["other"]);
    assert!(!queue.is_due("crashed", T0 + CLAIM_LEASE_MS - 1));

    assert_eq!(queue.tick(T0 + CLAIM_LEASE_MS, ok), ["crashed"]);
    assert!(queue
        .tick(T0 + CLAIM_LEASE_MS + SCHEDULER_TICK_MS, ok)
        .is_empty());
}

#[test]
fn permanent_failure_advances_or_disables_like_a_run() {
    let mut queue = Queue::default();
    queue.put("gone-once", T0 - 2, None);
    queue.put("gone-hourly", T0 - 1, Some(3_600));
    queue.put("next", T0, None);

    let posted = queue.tick(T0, |id| match id {
        "next" => Post::Ok,
        _ => Post::Failed {
            status: Some(404),
            retry_after_ms: None,
        },
    });
    assert_eq!(posted, ["next"]);
    assert!(!queue.row("gone-once").enabled);
    assert_eq!(
        queue.row("gone-hourly").next_run_at,
        format_iso_ms(T0 - 1 + HOUR_MS)
    );
    assert!(queue.tick(T0 + SCHEDULER_TICK_MS, ok).is_empty());
}

#[test]
fn prefix_resolution_refuses_missing_and_ambiguous_ids() {
    let ids = ["a1b2c3d4", "a1b2ffff", "c0ffee00", "c0ffee001", "d00d"];
    let reversed: Vec<&str> = ids.iter().rev().copied().collect();
    let resolve = |prefix: &str| {
        let verdict = resolve_scheduled_id(ids.iter().copied(), prefix);
        assert_eq!(
            verdict,
            resolve_scheduled_id(reversed.iter().copied(), prefix),
            "input order must not decide {prefix:?}"
        );
        verdict
    };

    assert_eq!(resolve("a1b2c"), IdResolution::Unique("a1b2c3d4"));
    assert_eq!(resolve("c0ffee001"), IdResolution::Unique("c0ffee001"));
    assert_eq!(resolve("d00d"), IdResolution::Unique("d00d"));

    assert_eq!(resolve("zz"), IdResolution::Missing);
    assert_eq!(resolve("A1B2C3"), IdResolution::Missing, "case-sensitive");
    assert_eq!(
        resolve("d00d0"),
        IdResolution::Missing,
        "longer than any id"
    );
    assert_eq!(resolve("a1b2%"), IdResolution::Missing);
    assert_eq!(resolve("a1b2_3d4"), IdResolution::Missing);
    assert_eq!(
        resolve_scheduled_id(std::iter::empty::<&str>(), "a1b2c3d4"),
        IdResolution::Missing
    );

    assert_eq!(resolve("a1b2"), IdResolution::Ambiguous);
    assert_eq!(
        resolve("c0ffee00"),
        IdResolution::Ambiguous,
        "an exact id with a longer sibling still refuses (legacy)"
    );
    assert_eq!(
        resolve(""),
        IdResolution::Missing,
        "an empty prefix never matches rows"
    );
    assert_eq!(resolve_scheduled_id(["only"], ""), IdResolution::Missing);
    assert_eq!(
        resolve_scheduled_id(["only"], &"x".repeat(129)),
        IdResolution::Missing,
        "an overlong prefix is refused"
    );

    for refused in ["zz", "a1b2"] {
        let reply = no_unique_match_text(refused);
        assert!(reply.contains(&format!("`{refused}`")), "{reply}");
        assert!(reply.contains("Use the full id from /schedule-list."));
    }
}
