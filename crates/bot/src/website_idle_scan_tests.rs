//! Idle counter scan: replay one member timeline against a reusing lane
//! and a scan-every-tick lane; the published counts must match.

use std::sync::Mutex as StdMutex;

use serde_json::json;
use twilight_gateway::Event;
use two_bot_core::apply_web_contract;
use two_bot_core::send_admission::{
    AdmissionError, AdmissionFuture, AdmissionPermit, SendAdmission, SendCompletion, SendCooldown,
    TokenKey, IN_FLIGHT_LEASE_MS,
};
use two_bot_testsupport::TestDatabase;

use super::*;
use crate::discord_test_common::{MockRest, ResponseGate, RestRequest, ScriptedResponse};

const GUILD: &str = "2222";
const PAGE: &str = "/api/v10/guilds/2222/members?";

type Truth = Arc<StdMutex<Vec<(u64, bool, Vec<&'static str>)>>>;

/// Members 1..=12; every tenth is a bot, and id 7 is a raid-window joiner.
fn truth() -> Truth {
    Arc::new(StdMutex::new(
        (1..=12).map(|id| (id, id % 10 == 0, vec![])).collect(),
    ))
}

async fn discord(truth: &Truth) -> MockRest {
    discord_with(truth, |_| {}).await
}

/// `after_page` runs once Discord has read a member page, before it answers.
async fn discord_with(
    truth: &Truth,
    after_page: impl Fn(&Truth) + Send + Sync + 'static,
) -> MockRest {
    let truth = Arc::clone(truth);
    MockRest::with_responder(move |request: &RestRequest| {
        if request.path.starts_with(PAGE) {
            let page: Vec<_> = truth.lock().unwrap().iter().map(|(id, bot, roles)| {
                json!({"user": {"id": id.to_string(), "bot": bot}, "roles": roles})
            }).collect();
            after_page(&truth);
            return ScriptedResponse::json(200, json!(page));
        }
        if request.path.ends_with("/guilds/2222") {
            let rungs = ["Bot", "Prospect", "Member"];
            let roles: Vec<_> = rungs
                .iter()
                .enumerate()
                .map(|(i, name)| json!({"id": (10 + i).to_string(), "name": name, "position": i}))
                .collect();
            return ScriptedResponse::json(200, json!({ "roles": roles }));
        }
        ScriptedResponse::status(404)
    })
    .await
}

fn rest(mock: &MockRest) -> ActionExecutor {
    crate::gateway::ensure_crypto_provider();
    ActionExecutor::with_proxy("synthetic-idle-scan-token".to_owned(), Some(mock.origin())).unwrap()
}

fn scans(mock: &MockRest) -> usize {
    let requests = mock.requests();
    requests.iter().filter(|r| r.path.starts_with(PAGE)).count()
}

async fn database() -> Option<TestDatabase> {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert!(
            std::env::var("GITHUB_ACTIONS").is_err(),
            "CI must supply the test database"
        );
        return None;
    };
    let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .unwrap();
    apply_web_contract(db.pool()).await.unwrap();
    for (anomaly, id) in two_bot_core::RAID_ANOMALIES.iter().zip([7, 17, 27]) {
        let (start, _) = two_bot_core::window_bounds(anomaly.start, anomaly.end).unwrap();
        sqlx::query("INSERT INTO members (guild_id, member_id, joined_at, is_bot) VALUES ($1,$2,$3::timestamptz,FALSE)")
            .bind(GUILD).bind(format!("{id}")).bind(start).execute(db.pool()).await.unwrap();
    }
    Some(db)
}

async fn tick(kind: Kind, db: &TestDatabase, rest: &ActionExecutor, lane: &ObservationLane) {
    let (_stop, shutdown) = watch::channel(false);
    run_once(kind, db.pool(), rest, GUILD, lane, &shutdown)
        .await
        .unwrap();
}

async fn count(db: &TestDatabase) -> i32 {
    let sql = "SELECT human_member_count FROM guild_counters WHERE guild_id = $1";
    sqlx::query_scalar(sql)
        .bind(GUILD)
        .fetch_one(db.pool())
        .await
        .unwrap()
}

async fn age(lane: &ObservationLane, by: Duration) {
    if let Some(roster) = lane.lock().await.as_mut() {
        roster.started_at -= by;
    }
}

#[derive(Debug)]
struct Predecessor {
    key: TokenKey,
    until: std::sync::OnceLock<Instant>,
    resume: std::sync::Once,
}

struct Released;

impl SendCompletion for Released {
    fn complete(
        self: Box<Self>,
        _: Option<SendCooldown>,
    ) -> AdmissionFuture<'static, Result<(), AdmissionError>> {
        Box::pin(async { Ok(()) })
    }
}

impl SendAdmission for Predecessor {
    fn token_key(&self) -> &TokenKey {
        &self.key
    }

    fn admit(&self) -> AdmissionFuture<'_, Result<AdmissionPermit, AdmissionError>> {
        Box::pin(async move {
            // Only the lease wait uses paused time. Database and loopback I/O use real time.
            let until = self.until.get_or_init(|| {
                tokio::time::pause();
                Instant::now() + Duration::from_millis(IN_FLIGHT_LEASE_MS as u64)
            });
            if Instant::now() < *until {
                return Err(AdmissionError::Blocked);
            }
            self.resume.call_once(tokio::time::resume);
            Ok(AdmissionPermit::new(Box::new(Released)))
        })
    }
}

fn held_executor(mock: &MockRest) -> ActionExecutor {
    crate::gateway::ensure_crypto_provider();
    let token = "synthetic-lease-token";
    let predecessor = Arc::new(Predecessor {
        key: TokenKey::for_bot_token(token).unwrap(),
        until: Default::default(),
        resume: std::sync::Once::new(),
    });
    ActionExecutor::with_admission(token.to_owned(), Some(mock.origin()), predecessor).unwrap()
}

#[tokio::test]
async fn counter_outlasts_a_dead_holder_and_rank_shares_its_first_scan() {
    let Some(db) = database().await else { return };
    let mock = discord(&truth()).await;
    let rest = held_executor(&mock);
    let lane = ObservationLane::default();
    lane.watch.disconnected();
    let began = Instant::now();
    tokio::time::timeout(WEBSITE_JOB_TIMEOUT, tick(Kind::Counter, &db, &rest, &lane))
        .await
        .expect("counter must finish within its registered timeout");
    assert!(began.elapsed() >= Duration::from_millis(IN_FLIGHT_LEASE_MS as u64));
    assert_eq!(scans(&mock), 1);
    tick(Kind::Rank, &db, &rest, &lane).await;
    assert_eq!(scans(&mock), 1, "the wait did not age the roster");
    db.close().await.unwrap();
}

/// Hold the guild roles response after the bot has seen the promotion.
async fn gated_promotion() -> (MockRest, Arc<ResponseGate>) {
    let page = json!([{"user": {"id": "1", "bot": false}, "roles": ["11", "12"]}]);
    let roles = json!([{"id": "11", "name": "Prospect"}, {"id": "12", "name": "Member"}]);
    MockRest::start_gated(
        vec![
            ScriptedResponse::json(200, page),
            ScriptedResponse::json(200, json!({"roles": roles})),
        ],
        ScriptedResponse::status(500),
    )
    .await
}

#[tokio::test]
async fn rank_keeps_the_promotion_when_an_older_counter_roster_publishes_first() {
    let Some(db) = database().await else { return };
    let people = truth();
    *people.lock().unwrap() = vec![(1, false, vec!["11"])];
    let old = discord(&people).await;
    let (new, gate) = gated_promotion().await;
    let (a, b) = (ObservationLane::default(), ObservationLane::default());
    let (old_rest, new_rest) = (rest(&old), rest(&new));
    tick(Kind::Counter, &db, &old_rest, &a).await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    people.lock().unwrap()[0].2.push("12");
    tick(Kind::Counter, &db, &new_rest, &b).await;
    let publish_old = async {
        gate.wait_for_request().await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        // The gateway notification has not reached the old bot yet.
        tick(Kind::Rank, &db, &old_rest, &a).await;
        gate.release();
    };
    tokio::join!(tick(Kind::Rank, &db, &new_rest, &b), publish_old);
    let members: i32 =
        sqlx::query_scalar("SELECT member_count FROM web_v1.rank_counts WHERE rank_key = 'member'")
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(members, 1);
    old.shutdown().await;
    new.shutdown().await;
    db.close().await.unwrap();
}

#[tokio::test]
async fn job_read_logs_the_cause_on_timeout_or_failure_but_not_for_missing_access() {
    use tracing::Instrument as _;

    let capture = crate::tracing_capture::global();
    let case = "website-read-failures";
    let mock = MockRest::start(
        vec![ScriptedResponse::status(403), ScriptedResponse::status(404)],
        ScriptedResponse::status(503),
    )
    .await;
    let lane = ObservationLane::default();
    async {
        let held = held_executor(&mock);
        let pending = scan_roster(Kind::Counter, now_iso(), &held, GUILD, &lane);
        assert!(tokio::time::timeout(Duration::from_secs(1), pending)
            .await
            .is_err());
        tokio::time::resume();
        assert_eq!(scans(&mock), 0);

        let ordinary = rest(&mock);
        for _ in 0..3 {
            assert!(matches!(
                scan_roster(Kind::Rank, now_iso(), &ordinary, GUILD, &lane).await,
                Err(ErrorClass::Rest)
            ));
        }
    }
    .instrument(tracing::info_span!("website_reads", capture_case = case))
    .await;
    let log = capture.text_for_case(case);
    let warnings: Vec<_> = log
        .lines()
        .filter(|line| line.starts_with("WARN") && line.contains("cause="))
        .collect();
    assert_eq!(warnings.len(), 2, "{log}");
    assert!(warnings[0].contains("admission_blocked"));
    assert!(warnings[1].contains("unavailable") && warnings[1].contains("rank"));
    for line in warnings {
        assert!(!line.contains(GUILD) && !line.contains("/guilds") && !line.contains("token"));
    }
}

#[tokio::test]
async fn rank_writes_after_a_mid_scan_cutoff_appear_in_rollback_delta() {
    use two_bot_cutover::rollback_delta::{export_delta, report};

    let Some(db) = database().await else { return };
    let (mock, gate) = gated_promotion().await;
    let lane = ObservationLane::default();
    let client = rest(&mock);
    let during_scan = async {
        gate.wait_for_request().await;
        let cutoff = now_iso();
        tokio::time::sleep(Duration::from_millis(5)).await;
        gate.release();
        cutoff
    };
    let (_, cutoff) = tokio::join!(tick(Kind::Rank, &db, &client, &lane), during_scan);
    let delta = report(db.pool(), cutoff.as_str()).await.unwrap();
    let counts = [
        "rank_snapshots",
        "member_ranks",
        "guild_counters",
        "counter_snapshots",
        "member_exclusions",
    ]
    .map(|name| {
        delta
            .tables
            .iter()
            .find(|t| t.table == name)
            .unwrap()
            .count
            .unwrap()
    });
    assert_eq!(counts, [2, 1, 1, 1, 3]);

    // A later counter tick must neither hide the rank write nor count as one.
    let after = now_iso();
    tick(Kind::Counter, &db, &client, &lane).await;
    for (since, expected) in [(cutoff, 2), (after, 0)] {
        let mut ranks = 0;
        export_delta(db.pool(), since.as_str(), &mut |line| {
            if serde_json::from_str::<Value>(&line).unwrap()["table"] == "rank_snapshots" {
                ranks += 1;
            }
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(ranks, expected);
    }
    mock.shutdown().await;
    db.close().await.unwrap();
}

#[tokio::test]
async fn idle_counter_replay_matches_a_scan_every_tick() {
    let Some(db) = database().await else { return };
    let truth = truth();
    let (idle, full) = (discord(&truth).await, discord(&truth).await);
    let (idle_rest, full_rest) = (rest(&idle), rest(&full));
    let lane = ObservationLane::default();
    let minute = Duration::from_secs(60);
    type Change = fn(&mut Vec<(u64, bool, Vec<&'static str>)>);
    let timeline: [(Option<Change>, Duration, bool); 11] = [
        (None, Duration::ZERO, true),
        (None, minute, false),
        (Some(|t| t.push((100, false, vec![]))), minute, true),
        (None, minute, false),
        (Some(|t| t.push((101, true, vec![]))), minute, true),
        (Some(|t| t.retain(|m| m.0 != 3)), minute, true),
        (Some(|t| t[4].2 = vec!["11"]), minute, true),
        (Some(|t| t.retain(|m| m.0 != 7)), minute, true),
        (None, minute * 14, false),
        (None, minute * 2, true),
        (None, minute, false),
    ];
    for (index, (change, wait, scan)) in timeline.into_iter().enumerate() {
        if let Some(change) = change {
            change(&mut truth.lock().unwrap());
            lane.watch.mark_dirty();
        }
        age(&lane, wait).await;
        let before = scans(&idle);
        tick(Kind::Counter, &db, &idle_rest, &lane).await;
        assert_eq!(scans(&idle) - before, usize::from(scan), "step {index}");
        let reused = count(&db).await;
        let full_lane = ObservationLane::default();
        tick(Kind::Counter, &db, &full_rest, &full_lane).await;
        assert_eq!(reused, count(&db).await, "step {index}");
    }
    db.close().await.unwrap();
}

/// No event reports a member who leaves during an outage, so every counter tick
/// has to look. One stale mark at the disconnect would miss the second leaver.
#[tokio::test]
async fn an_outage_scans_every_counter_tick_and_a_resume_restores_reuse() {
    let Some(db) = database().await else { return };
    let truth = truth();
    let mock = discord(&truth).await;
    let rest = rest(&mock);
    let lane = ObservationLane::default();
    let minute = Duration::from_secs(60);
    let leave = |id: u64| truth.lock().unwrap().retain(|member| member.0 != id);
    tick(Kind::Counter, &db, &rest, &lane).await;
    let humans = count(&db).await;

    lane.watch.disconnected();
    for (left, id) in [(1, 3), (2, 4)] {
        leave(id);
        age(&lane, minute).await;
        tick(Kind::Counter, &db, &rest, &lane).await;
        assert_eq!(count(&db).await, humans - left);
        assert_eq!(scans(&mock) as i32, 1 + left);
        tick(Kind::Rank, &db, &rest, &lane).await;
        assert_eq!(scans(&mock) as i32, 1 + left, "rank shares the fresh scan");
    }

    lane.watch.observe(&Event::Resumed, GUILD);
    age(&lane, minute).await;
    tick(Kind::Counter, &db, &rest, &lane).await;
    assert_eq!(scans(&mock), 3, "the idle fast path is back");
    db.close().await.unwrap();
}

/// The generation is read before the first page request: a member who leaves
/// after Discord read the page is gone from the next tick, not in 15 minutes.
#[tokio::test]
async fn a_change_during_a_scan_makes_the_next_tick_scan_again() {
    let Some(db) = database().await else { return };
    let truth = truth();
    let lane = ObservationLane::default();
    let watch = lane.watch;
    let mock = discord_with(&truth, move |truth| {
        let mut members = truth.lock().unwrap();
        let before = members.len();
        members.retain(|member| member.0 != 3);
        if members.len() != before {
            watch.mark_dirty();
        }
    })
    .await;
    let rest = rest(&mock);
    tick(Kind::Counter, &db, &rest, &lane).await;
    let humans = count(&db).await;
    for (scanned, left) in [(2, 1), (2, 1)] {
        age(&lane, Duration::from_secs(60)).await;
        tick(Kind::Counter, &db, &rest, &lane).await;
        assert_eq!(scans(&mock), scanned);
        assert_eq!(count(&db).await, humans - left);
    }
    db.close().await.unwrap();
}

fn member_add_event(guild: &str, id: &str, roles: &[&str]) -> Event {
    Event::MemberAdd(Box::new(
        serde_json::from_value(json!({
            "guild_id": guild,
            "user": {"id": id, "username": "member", "discriminator": "0", "bot": false},
            "roles": roles,
            "deaf": false,
            "mute": false,
            "flags": 0,
            "pending": false,
            "joined_at": "2026-09-28T00:00:00.000000+00:00"
        }))
        .unwrap(),
    ))
}

fn member_update_event(guild: &str, id: &str, roles: &[&str]) -> Event {
    Event::MemberUpdate(Box::new(
        serde_json::from_value(json!({
            "guild_id": guild,
            "user": {"id": id, "username": "member", "discriminator": "0", "bot": false},
            "roles": roles,
            "pending": false,
            "joined_at": "2026-09-28T00:00:00.000000+00:00"
        }))
        .unwrap(),
    ))
}

fn member_remove_event(guild: &str, id: &str) -> Event {
    Event::MemberRemove(
        serde_json::from_value(json!({
            "guild_id": guild,
            "user": {"id": id, "username": "member", "discriminator": "0"}
        }))
        .unwrap(),
    )
}

/// A scan taken while Discord's REST member list still lags behind a member
/// add, update or remove must not be reused as current until REST catches up.
#[tokio::test]
async fn a_scan_lagging_behind_a_member_event_is_not_reused() {
    let Some(db) = database().await else { return };
    let truth = truth();
    let mock = discord(&truth).await;
    let rest = rest(&mock);
    let lane = ObservationLane::default();
    let minute = Duration::from_secs(60);

    tick(Kind::Counter, &db, &rest, &lane).await;
    let humans = count(&db).await;
    assert_eq!(scans(&mock), 1);

    // Foreign guild event is ignored and keeps reuse intact.
    lane.watch
        .observe(&member_add_event("3333", "999", &[]), GUILD);
    age(&lane, minute).await;
    tick(Kind::Counter, &db, &rest, &lane).await;
    assert_eq!(scans(&mock), 1);

    // MemberAdd lags: scan is not reused even immediately or after a minute.
    lane.watch
        .observe(&member_add_event(GUILD, "100", &["11"]), GUILD);
    tick(Kind::Counter, &db, &rest, &lane).await;
    assert_eq!(scans(&mock), 2);
    assert_eq!(count(&db).await, humans);
    tick(Kind::Counter, &db, &rest, &lane).await;
    assert_eq!(scans(&mock), 3, "lagged add scan is not reused immediately");
    truth.lock().unwrap().push((100, false, vec!["11"]));
    age(&lane, minute).await;
    tick(Kind::Counter, &db, &rest, &lane).await;
    assert_eq!(scans(&mock), 4);
    assert_eq!(count(&db).await, humans + 1);
    age(&lane, minute).await;
    tick(Kind::Counter, &db, &rest, &lane).await;
    assert_eq!(scans(&mock), 4, "settled add restores reuse");

    // MemberUpdate lags: stale role set is not reused; role order does not matter.
    lane.watch
        .observe(&member_update_event(GUILD, "100", &["12", "11"]), GUILD);
    tick(Kind::Counter, &db, &rest, &lane).await;
    assert_eq!(scans(&mock), 5);
    age(&lane, minute).await;
    tick(Kind::Counter, &db, &rest, &lane).await;
    assert_eq!(scans(&mock), 6, "lagged role update scan is not reused");
    truth
        .lock()
        .unwrap()
        .iter_mut()
        .find(|member| member.0 == 100)
        .unwrap()
        .2 = vec!["11", "12"];
    age(&lane, minute).await;
    tick(Kind::Counter, &db, &rest, &lane).await;
    assert_eq!(scans(&mock), 7);
    age(&lane, minute).await;
    tick(Kind::Counter, &db, &rest, &lane).await;
    assert_eq!(scans(&mock), 7, "settled role update restores reuse");

    // MemberRemove lags: scan still listing the departed member is not reused.
    lane.watch.observe(&member_remove_event(GUILD, "3"), GUILD);
    tick(Kind::Counter, &db, &rest, &lane).await;
    assert_eq!(scans(&mock), 8);
    assert_eq!(count(&db).await, humans + 1);
    age(&lane, minute).await;
    tick(Kind::Counter, &db, &rest, &lane).await;
    assert_eq!(scans(&mock), 9, "lagged remove scan is not reused");
    truth.lock().unwrap().retain(|member| member.0 != 3);
    age(&lane, minute).await;
    tick(Kind::Counter, &db, &rest, &lane).await;
    assert_eq!(scans(&mock), 10);
    assert_eq!(count(&db).await, humans);
    age(&lane, minute).await;
    tick(Kind::Counter, &db, &rest, &lane).await;
    assert_eq!(scans(&mock), 10, "settled remove restores reuse");

    mock.shutdown().await;
    db.close().await.unwrap();
}

const _: () = assert!(24 * 60 * 60 / ROSTER_RECONCILE_INTERVAL.as_secs() <= 96);
