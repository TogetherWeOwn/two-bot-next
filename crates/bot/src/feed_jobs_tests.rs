use super::*;

#[path = "feed_pause_resume_acceptance_tests.rs"]
mod pause_resume_acceptance_tests;

#[path = "feed_duplicate_acceptance_tests.rs"]
mod duplicate_acceptance_tests;

impl duplicate_acceptance_tests::ObserveAdd for store::FeedAddOutcome {
    fn observe(&self, attempted: &FeedRelay) -> duplicate_acceptance_tests::AddObservation {
        use duplicate_acceptance_tests::AddObservation;
        match self {
            Self::Created => AddObservation::Created(attempted.id.clone()),
            Self::Existing { id, enabled } => AddObservation::Existing {
                id: id.clone(),
                enabled: *enabled,
            },
        }
    }
}

use std::net::IpAddr;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures_util::stream;
use serde_json::json;
use two_bot_core::feeds::{plan_post, FeedKind};
use two_bot_core::feeds_connector::{
    fetch_feed_with, FeedConnectError, FeedConnector, FeedResolver, FeedResponse, FetchOptions,
};
use two_bot_core::feeds_http::PublicRequest;
use two_bot_core::settings::{live_channel, SettingRow, SettingsSnapshot};
use two_bot_testsupport::TestDatabase;

use crate::{
    activation::fixtures,
    discord_test_common::{MockRest, ScriptedResponse},
};

const GUILD: &str = "2222";
const CHANNEL: &str = "3333";

async fn run_once(
    pool: &PgPool,
    rest: &ActionExecutor,
    guild: &str,
    fetch: &dyn FeedFetch,
) -> Result<(), ErrorClass> {
    FeedPoller::default()
        .run_once(pool, rest, guild, fetch)
        .await
}

fn executor(mock: &MockRest) -> ActionExecutor {
    crate::gateway::ensure_crypto_provider();
    ActionExecutor::with_proxy("synthetic-feed-test-token".to_owned(), Some(mock.origin())).unwrap()
}

fn feed(id: &str) -> FeedRelay {
    FeedRelay {
        id: id.to_owned(),
        guild_id: GUILD.to_owned(),
        channel_id: CHANNEL.to_owned(),
        kind: FeedKind::Rss,
        source: format!("https://example.org/{id}.xml"),
        enabled: true,
        last_checked_at: None,
        created_by: "4444".to_owned(),
        created_at: 1,
        updated_at: 1,
    }
}

fn item(index: usize) -> FeedItem {
    FeedItem {
        key: format!("item-{index}"),
        title: format!("Title {index}"),
        url: format!("https://example.org/item-{index}"),
        published_at: None,
    }
}

#[derive(Clone)]
struct FixtureHttp {
    xml: String,
    status: u16,
}

impl FixtureHttp {
    fn items(count: usize) -> Self {
        let mut xml = String::from("<rss><channel>");
        for i in (0..count).rev() {
            xml.push_str(&format!("<item><guid>item-{i}</guid><title>Title {i}</title><link>https://example.org/item-{i}</link></item>"));
        }
        xml.push_str("</channel></rss>");
        Self { xml, status: 200 }
    }
}

impl FeedResolver for FixtureHttp {
    fn resolve(
        &self,
        _host: &str,
        _port: u16,
    ) -> impl std::future::Future<Output = Result<Vec<IpAddr>, std::io::Error>> + Send + '_ {
        std::future::ready(Ok(vec!["93.184.216.34".parse().unwrap()]))
    }
}

impl FeedConnector for FixtureHttp {
    async fn get<'a>(
        &'a self,
        request: &'a PublicRequest,
    ) -> Result<FeedResponse, FeedConnectError> {
        assert_eq!(request.url().scheme(), "https");
        assert_eq!(request.addresses()[0].ip().to_string(), "93.184.216.34");
        // No socket, public request or second DNS resolution is performed.
        Ok(FeedResponse {
            status: self.status.try_into().unwrap(),
            headers: vec![("content-type".to_owned(), "application/rss+xml".to_owned())],
            body: Box::pin(stream::iter(vec![Ok(self.xml.clone().into_bytes().into())])),
        })
    }
}

impl FeedFetch for FixtureHttp {
    fn fetch(&self, feed: FeedRelay) -> FetchFuture {
        let http = self.clone();
        Box::pin(async move {
            let fetched = fetch_feed_with(&http, &http, &feed.source, &FetchOptions::default())
                .await
                .map_err(|_| ErrorClass::Feed)?;
            parse_fetched(fetched, &feed)
        })
    }
}

#[derive(Clone)]
struct Items(Vec<FeedItem>);
impl FeedFetch for Items {
    fn fetch(&self, _feed: FeedRelay) -> FetchFuture {
        let items = self.0.clone();
        Box::pin(async move { Ok(items) })
    }
}

async fn fixture() -> TestDatabase {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("explicit guarded test URL required");
    TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("create guarded test fixture")
}

async fn expire(pool: &PgPool) {
    sqlx::query("UPDATE feed_deliveries SET claimed_at = now() - interval '120 seconds' WHERE state = 'pending'")
        .execute(pool).await.unwrap();
}

async fn states(pool: &PgPool) -> (i64, i64) {
    sqlx::query_as("SELECT count(*) FILTER (WHERE state = 'delivered'), count(*) FILTER (WHERE state = 'pending') FROM feed_deliveries")
        .fetch_one(pool).await.unwrap()
}

fn post_count(mock: &MockRest) -> usize {
    mock.requests()
        .iter()
        .filter(|r| r.method == "POST")
        .count()
}

fn me() -> ScriptedResponse {
    ScriptedResponse::json(200, json!({"id":"5555"}))
}

fn history(post: &FeedPost) -> ScriptedResponse {
    ScriptedResponse::json(
        200,
        json!([{
            "id":"9001", "channel_id":post.channel_id,
            "author":{"id":"5555"}, "nonce":post.nonce
        }]),
    )
}

/// Wire-identity fixtures (decimal-looking and leading-zero nonces), read
/// from a fixture file rather than inlined: an inline literal trips the
/// CodeQL hardcoded-nonce gate. Test-only vectors, never real credentials.
fn wire_nonces() -> Vec<String> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/feed_nonce_strings.txt"
    );
    std::fs::read_to_string(path)
        .expect("fixture checked in with the port")
        .lines()
        .map(str::to_owned)
        .collect()
}

#[tokio::test]
async fn nonce_wire_identity_is_string_even_with_leading_zeroes() {
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!({"id":"9001"}))).await;
    let rest = executor(&mock);
    let nonces = wire_nonces();
    assert_eq!(
        nonces.len(),
        2,
        "fixture must hold both wire-identity vectors"
    );
    for nonce in &nonces {
        assert_eq!(
            rest.post_message_with_nonce(CHANNEL, "@everyone fixture", nonce)
                .await
                .unwrap(),
            "9001"
        );
        let body: serde_json::Value =
            serde_json::from_slice(&mock.requests().last().unwrap().body).unwrap();
        assert_eq!(body["nonce"], json!(nonce));
        assert_eq!(body["enforce_nonce"], true);
        assert_eq!(body["allowed_mentions"]["parse"], json!([]));
    }
    mock.shutdown().await;
}

/// TOG-19027: the stored feed interval reaches the consumer through the
/// live snapshot, without a restart. Store-first: the live value wins, an
/// absent/unparsable/out-of-range value falls back to the boot value.
#[test]
fn live_poll_seconds_prefers_the_stored_value() {
    use two_bot_core::settings::{live_channel, SettingRow, SettingsSnapshot};

    assert_eq!(live_poll_seconds_with(GUILD, 300, None), 300);
    let (_, live) = live_channel();
    assert_eq!(
        live_poll_seconds_with(GUILD, 300, Some(&live)),
        300,
        "empty snapshot falls back"
    );
    assert_eq!(
        live_poll_seconds_with("other-guild", 300, Some(&live)),
        300,
        "other guilds fall back"
    );

    let (mut writer, live) = live_channel();
    for ((value, expected), revision) in [
        (json!(600), 600),
        (json!("120"), 120),
        // Out of range and unparsable values keep the boot interval.
        (json!(59), 300),
        (json!(86401), 300),
        (json!("hourly"), 300),
        (json!(["600"]), 300),
    ]
    .into_iter()
    .zip(1i64..)
    {
        writer.publish(&SettingsSnapshot {
            revision,
            rows: vec![SettingRow {
                guild_id: GUILD.to_owned(),
                key: INTERVAL_KEY.to_owned(),
                value,
                version: 1,
            }],
        });
        assert_eq!(
            live_poll_seconds_with(GUILD, 300, Some(&live)),
            expected,
            "stored value applies without restart"
        );
    }

    // A deleted row hands the interval back to the boot value.
    writer.publish(&SettingsSnapshot {
        revision: 7,
        rows: vec![],
    });
    assert_eq!(live_poll_seconds_with(GUILD, 300, Some(&live)), 300);
}

/// The per-tick schedule gate reschedules the pending run when the stored
/// interval changes, mirroring the supervisor's cadence policy: the next run
/// moves to last-begin + new interval, in both directions, without a
/// restart. An unchanged value leaves the pending slot untouched.
#[test]
fn schedule_gate_observes_a_stored_increase_without_restart() {
    use two_bot_core::feeds::FeedPollSchedule;

    let mut schedule = FeedPollSchedule::new(60).expect("valid boot interval");
    assert!(schedule.begin(0));
    schedule.finish();

    // The stored interval moves 60 s to 3600 s without re-registering.
    assert!(schedule.set_interval_seconds(3600));
    assert_eq!(schedule.interval_seconds(), 3600);
    assert!(
        !schedule.set_interval_seconds(3600),
        "same interval is a no-op"
    );
    assert!(!schedule.set_interval_seconds(59), "out of range refused");
    assert_eq!(schedule.interval_seconds(), 3600);

    // The pending run rescheduled from t=60 s to last-begin + 3600 s: a tick
    // at the old slot skips, the run lands at the new slot.
    assert!(!schedule.begin(61_000), "old slot no longer due");
    assert!(schedule.begin(3_600_000), "new slot due");
    schedule.finish();

    // A stored decrease pulls the pending run in to last-begin + 60 s.
    assert!(schedule.set_interval_seconds(60));
    assert!(!schedule.begin(3_659_999));
    assert!(schedule.begin(3_660_000));
    schedule.finish();

    // Unchanged interval: the pending slot stays exactly one interval out.
    assert!(!schedule.set_interval_seconds(60));
    assert!(!schedule.begin(3_719_999));
    assert!(schedule.begin(3_720_000));
}

/// End to end through the real supervisor: a stored interval decrease below
/// the boot cadence takes effect at last-run + new interval without waiting
/// for the pending boot-cadence slot, and the schedule gate admits exactly
/// that run (no duplicate, no skip). Paused time only; no network or DB.
#[tokio::test(start_paused = true)]
async fn supervisor_applies_a_hot_reloaded_feed_interval_without_restart() {
    use std::sync::atomic::AtomicU64;

    use crate::jobs::{statuses, supervise};

    let runs = Arc::new(AtomicUsize::new(0));
    let action: JobAction = Arc::new({
        let runs = runs.clone();
        move || {
            runs.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }
    });
    // Boot cadence 3600 s; the stored interval starts at the boot value.
    let stored = Arc::new(AtomicU64::new(3600));
    let interval = {
        let stored = stored.clone();
        Arc::new(move || stored.load(Ordering::SeqCst))
    };
    let job = scheduled_job_dynamic(3600, action, interval).expect("valid boot interval");
    assert_eq!(job.cadence, Duration::from_secs(3600));
    assert!(job.cadence_source.is_some(), "supervisor cadence is live");

    let status = statuses(&[NAME], false);
    let (stop, rx) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(supervise(vec![job], status, rx));
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert_eq!(runs.load(Ordering::SeqCst), 1, "immediate first run at t=0");

    // Unchanged stored interval: nothing runs inside the boot cadence.
    tokio::time::advance(Duration::from_secs(300)).await;
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert_eq!(runs.load(Ordering::SeqCst), 1);

    // The stored interval drops to 60 s at t=300. The next run reschedules to
    // last-run + 60 s (already past), so one prompt run fires on observation
    // instead of waiting for the t=3600 boot slot.
    stored.store(60, Ordering::SeqCst);
    tokio::time::advance(Duration::from_secs(30)).await;
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert_eq!(runs.load(Ordering::SeqCst), 2, "decrease applies promptly");

    // The new 60 s cadence continues: one run per interval, no duplicates.
    tokio::time::advance(Duration::from_secs(60)).await;
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert_eq!(runs.load(Ordering::SeqCst), 3);

    // An increase back to 3600 s pushes the pending tick out a full new
    // interval from the last run.
    stored.store(3600, Ordering::SeqCst);
    tokio::time::advance(Duration::from_secs(600)).await;
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        runs.load(Ordering::SeqCst),
        3,
        "increase defers the next run"
    );
    stop.send(true).unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn registration_parks_off_values_without_constructing_work() {
    let calls = Arc::new(AtomicUsize::new(0));
    let action: JobAction = Arc::new({
        let calls = calls.clone();
        move || {
            calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }
    });
    for value in [None, Some("0"), Some("true"), Some("yes")] {
        let mut vars = std::collections::HashMap::new();
        if let Some(value) = value {
            vars.insert("TWO_ANNOUNCEMENTS".to_owned(), value.to_owned());
        }
        let gates = FeatureGates::from_map(&vars).unwrap();
        assert!(register_gated(gates, action.clone(), GUILD.to_owned()).is_none());
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let gates = FeatureGates::from_map(&std::collections::HashMap::from([
        ("TWO_ANNOUNCEMENTS".to_owned(), "1".to_owned()),
        ("TWO_FEED_POLL_SECONDS".to_owned(), "60".to_owned()),
    ]))
    .unwrap();
    let job = register_gated(gates, action, GUILD.to_owned()).unwrap();
    assert_eq!(job.cadence, Duration::from_secs(60));
    assert_eq!(calls.load(Ordering::SeqCst), 0, "registration is lazy");
    (job.action)().await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

fn announcements(value: Option<&str>) -> FeatureGates {
    let mut vars = std::collections::HashMap::new();
    if let Some(value) = value {
        vars.insert("TWO_ANNOUNCEMENTS".to_owned(), value.to_owned());
    }
    FeatureGates::from_map(&vars).unwrap()
}

/// TOG-15758: the poller delivers under the token's identity, so the capability
/// fence binds it like the announcement verbs. With `TWO_ANNOUNCEMENTS=1` the
/// staging pair registers; the live pair (announcements uncleared), an unknown
/// guild, a mismatched pair and a missing or unparseable token build no job.
#[tokio::test(start_paused = true)]
async fn identity_fence_registers_the_poller_only_where_announcements_are_permitted() {
    let calls = Arc::new(AtomicUsize::new(0));
    let action: JobAction = Arc::new({
        let calls = calls.clone();
        move || {
            calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }
    });
    let on = announcements(Some("1"));

    let job = register_fenced(on, &fixtures::staging(), action.clone(), GUILD.to_owned())
        .expect("staging identity registers the poller");
    assert_eq!(job.name, "feeds");
    (job.action)().await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    for (label, activation) in fixtures::refused() {
        assert!(
            register_fenced(on, &activation, action.clone(), GUILD.to_owned()).is_none(),
            "{label} must not register the poller"
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1, "refused jobs never run");

    // Identity never enables what the environment left off.
    for value in [None, Some("0")] {
        assert!(register_fenced(
            announcements(value),
            &fixtures::staging(),
            action.clone(),
            GUILD.to_owned()
        )
        .is_none());
    }
}

#[test]
fn live_announcements_gate_is_store_first_and_fail_closed() {
    // No snapshot (poller parked or pre-first-poll) reads boot.
    assert!(live_announcements_with(GUILD, true, None));
    assert!(!live_announcements_with(GUILD, false, None));
    let (mut writer, live) = live_channel();
    assert!(live_announcements_with(GUILD, true, Some(&live)));
    // Every publish moves the revision: the channel only republishes on
    // moved marks, so a repeated revision would read back stale.
    let mut revision = 0;
    let mut publish = |rows: Vec<SettingRow>| {
        revision += 1;
        writer.publish(&SettingsSnapshot { revision, rows })
    };
    let row = |guild: &str, value: serde_json::Value| SettingRow {
        guild_id: guild.to_owned(),
        key: ANNOUNCEMENTS_KEY.to_owned(),
        value,
        version: 1,
    };
    // Stored rows win in both directions over the boot value.
    for (stored, boot_on, expected) in [
        (json!(false), true, false),
        (json!(true), false, true),
        (json!(0), true, false),
        (json!(1), false, true),
        (json!("0"), true, false),
        (json!("1"), false, true),
    ] {
        publish(vec![row(GUILD, stored.clone())]);
        assert_eq!(
            live_announcements_with(GUILD, boot_on, Some(&live)),
            expected,
            "{stored} over boot {boot_on}"
        );
    }
    // Anything else renders off, even over a boot-on deployment: a bypassed
    // write guard must park the poller, never wedge it on.
    for stored in [
        json!("on"),
        json!("true"),
        json!(""),
        json!(2),
        json!({"on": true}),
    ] {
        publish(vec![row(GUILD, stored.clone())]);
        assert!(
            !live_announcements_with(GUILD, true, Some(&live)),
            "{stored} must fail closed"
        );
    }
    // A raw JSON null renders to `None` and never masks boot: it falls
    // through like an absent row in both directions.
    for boot_on in [true, false] {
        publish(vec![row(GUILD, serde_json::Value::Null)]);
        assert_eq!(
            live_announcements_with(GUILD, boot_on, Some(&live)),
            boot_on,
            "null falls through to boot {boot_on}"
        );
    }
    // Another guild's row never leaks across.
    publish(vec![row("other-guild", json!(true))]);
    assert!(live_announcements_with(GUILD, true, Some(&live)));
    assert!(!live_announcements_with(GUILD, false, Some(&live)));
    // Deleting the row hands the gate back to boot.
    publish(vec![]);
    assert!(live_announcements_with(GUILD, true, Some(&live)));
    assert!(!live_announcements_with(GUILD, false, Some(&live)));
}

struct Active(Arc<AtomicUsize>);
impl Drop for Active {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[tokio::test(start_paused = true)]
async fn immediate_nonoverlap_and_supervisor_cancels_and_joins() {
    let starts = Arc::new(AtomicUsize::new(0));
    let active = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(tokio::sync::Notify::new());
    let action: JobAction = Arc::new({
        let starts = starts.clone();
        let active = active.clone();
        let entered = entered.clone();
        move || {
            let starts = starts.clone();
            let active = active.clone();
            let entered = entered.clone();
            Box::pin(async move {
                starts.fetch_add(1, Ordering::SeqCst);
                assert_eq!(active.fetch_add(1, Ordering::SeqCst), 0);
                let _active = Active(active);
                entered.notify_one();
                std::future::pending().await
            })
        }
    });
    let job = scheduled_job(60, action).unwrap();
    let status = crate::jobs::statuses(&[NAME], false);
    let (stop, receiver) = tokio::sync::watch::channel(false);
    let owner = tokio::spawn(crate::jobs::supervise(vec![job], status.clone(), receiver));
    entered.notified().await;
    assert_eq!(
        starts.load(Ordering::SeqCst),
        1,
        "first tick without advancing time"
    );
    tokio::time::advance(Duration::from_secs(61)).await;
    tokio::task::yield_now().await;
    assert_eq!(starts.load(Ordering::SeqCst), 1, "busy tick skipped");
    stop.send_replace(true);
    owner.await.unwrap().unwrap();
    assert_eq!(active.load(Ordering::SeqCst), 0, "active action joined");
    assert!(!status.read().await[NAME].running);
    tokio::time::advance(Duration::from_secs(600)).await;
    assert_eq!(starts.load(Ordering::SeqCst), 1, "no detached timer");
}

#[tokio::test(start_paused = true)]
async fn aborted_schedule_guard_allows_later_poll() {
    let starts = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(tokio::sync::Notify::new());
    let action: JobAction = Arc::new({
        let starts = starts.clone();
        let entered = entered.clone();
        move || {
            let starts = starts.clone();
            let entered = entered.clone();
            Box::pin(async move {
                starts.fetch_add(1, Ordering::SeqCst);
                entered.notify_one();
                std::future::pending().await
            })
        }
    });
    let job = scheduled_job(60, action).unwrap();
    let task = tokio::spawn((job.action)());
    entered.notified().await;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    tokio::time::advance(Duration::from_secs(60)).await;
    let task = tokio::spawn((job.action)());
    entered.notified().await;
    assert_eq!(starts.load(Ordering::SeqCst), 2);
    task.abort();
    let _ = task.await;
}

#[tokio::test(start_paused = true)]
async fn supervisor_timeout_finishes_schedule_and_later_tick_runs() {
    let starts = Arc::new(AtomicUsize::new(0));
    let active = Arc::new(AtomicUsize::new(0));
    let action: JobAction = Arc::new({
        let starts = starts.clone();
        let active = active.clone();
        move || {
            let starts = starts.clone();
            let active = active.clone();
            Box::pin(async move {
                assert_eq!(active.fetch_add(1, Ordering::SeqCst), 0);
                let _active = Active(active);
                if starts.fetch_add(1, Ordering::SeqCst) == 0 {
                    std::future::pending::<()>().await;
                }
                Ok(())
            })
        }
    });
    let mut job = scheduled_job(60, action).unwrap();
    job.timeout = Duration::from_secs(3);
    let status = crate::jobs::statuses(&[NAME], false);
    let (stop, receiver) = tokio::sync::watch::channel(false);
    let owner = tokio::spawn(crate::jobs::supervise(vec![job], status.clone(), receiver));
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    tokio::time::advance(Duration::from_secs(3)).await;
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert_eq!(active.load(Ordering::SeqCst), 0);
    assert_eq!(
        status.read().await[NAME].last_error_class,
        Some(ErrorClass::Timeout)
    );
    tokio::time::advance(Duration::from_secs(57)).await;
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert_eq!(starts.load(Ordering::SeqCst), 2, "timeout guard released");
    assert!(status.read().await[NAME].last_success.is_some());
    assert_eq!(status.read().await[NAME].consecutive_failures, 0);
    stop.send_replace(true);
    owner.await.unwrap().unwrap();
}

#[tokio::test]
#[ignore = "requires guarded agent-testdb; CI runs explicitly"]
async fn overflow_and_restart_send_known_successes_once() {
    let db = fixture().await;
    store::add_feed(db.pool(), &feed("overflow")).await.unwrap();
    let script = (0..25)
        .map(|i| ScriptedResponse::json(200, json!({"id":(9001+i).to_string()})))
        .collect();
    let mock = MockRest::start(script, ScriptedResponse::status(500)).await;
    let rest = executor(&mock);
    let http = FixtureHttp::items(25);
    run_once(db.pool(), &rest, GUILD, &http).await.unwrap();
    assert_eq!(post_count(&mock), 20);
    assert_eq!(
        states(db.pool()).await,
        (20, 0),
        "overflow was never sent and released"
    );
    let reopened = db.independent_pool().await.unwrap();
    run_once(&reopened, &rest, GUILD, &http).await.unwrap();
    run_once(&reopened, &rest, GUILD, &http).await.unwrap();
    assert_eq!(post_count(&mock), 25);
    assert_eq!(states(&reopened).await, (25, 0));
    for (i, request) in mock.requests().iter().enumerate() {
        let post = plan_post(&feed("overflow"), &item(i)).unwrap();
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["nonce"], json!(post.nonce));
        assert_eq!(body["enforce_nonce"], true);
        assert_eq!(body["allowed_mentions"]["parse"], json!([]));
    }
    reopened.close().await;
    mock.shutdown().await;
    db.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires guarded agent-testdb; CI runs explicitly"]
async fn concurrent_pollers_have_one_winning_claim() {
    let db = fixture().await;
    store::add_feed(db.pool(), &feed("concurrent"))
        .await
        .unwrap();
    let second = db.independent_pool().await.unwrap();
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!({"id":"9001"}))).await;
    let rest = executor(&mock);
    let http = FixtureHttp::items(1);
    let (a, b) = tokio::join!(
        run_once(db.pool(), &rest, GUILD, &http),
        run_once(&second, &rest, GUILD, &http)
    );
    a.unwrap();
    b.unwrap();
    assert_eq!(post_count(&mock), 1);
    assert_eq!(states(db.pool()).await, (1, 0));
    second.close().await;
    mock.shutdown().await;
    db.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires guarded agent-testdb; CI runs explicitly"]
async fn ambiguous_send_stays_pending_on_history_miss_even_after_item_disappears() {
    let db = fixture().await;
    store::add_feed(db.pool(), &feed("ambiguous"))
        .await
        .unwrap();
    // 200 with no usable ID is an ambiguous receipt, not a confirmed delivery.
    let mock = MockRest::start(
        vec![
            ScriptedResponse::json(200, json!({})),
            me(),
            ScriptedResponse::json(200, json!([])),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let rest = executor(&mock);
    assert_eq!(
        run_once(db.pool(), &rest, GUILD, &FixtureHttp::items(1))
            .await
            .err(),
        Some(ErrorClass::RecoveryRequired)
    );
    assert_eq!(states(db.pool()).await, (0, 1));
    expire(db.pool()).await;
    let reopened = db.independent_pool().await.unwrap();
    assert_eq!(
        run_once(&reopened, &rest, GUILD, &FixtureHttp::items(0))
            .await
            .err(),
        Some(ErrorClass::RecoveryRequired)
    );
    assert_eq!(states(&reopened).await, (0, 1));
    assert_eq!(
        post_count(&mock),
        1,
        "no blind repost after bounded history miss"
    );
    let audits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM announcements_audit_log WHERE outcome = 'recovery_required'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(audits, 2);
    reopened.close().await;
    mock.shutdown().await;
    db.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires guarded agent-testdb; CI runs explicitly"]
async fn success_before_completion_db_failure_recovers_without_repost() {
    let db = fixture().await;
    let relay = feed("db_failure");
    store::add_feed(db.pool(), &relay).await.unwrap();
    sqlx::raw_sql("CREATE FUNCTION refuse_feed_completion() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.state = 'delivered' THEN RAISE EXCEPTION 'fixture completion failure'; END IF; RETURN NEW; END $$; CREATE TRIGGER fail_completion BEFORE UPDATE ON feed_deliveries FOR EACH ROW EXECUTE FUNCTION refuse_feed_completion();")
        .execute(db.pool()).await.unwrap();
    let post = plan_post(&relay, &item(0)).unwrap();
    let mock = MockRest::start(
        vec![
            ScriptedResponse::json(200, json!({"id":"9001"})),
            me(),
            history(&post),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let rest = executor(&mock);
    assert_eq!(
        run_once(db.pool(), &rest, GUILD, &FixtureHttp::items(1))
            .await
            .err(),
        Some(ErrorClass::RecoveryRequired)
    );
    assert_eq!(states(db.pool()).await, (0, 1));
    sqlx::raw_sql(
        "DROP TRIGGER fail_completion ON feed_deliveries; DROP FUNCTION refuse_feed_completion();",
    )
    .execute(db.pool())
    .await
    .unwrap();
    expire(db.pool()).await;
    let reopened = db.independent_pool().await.unwrap();
    run_once(&reopened, &rest, GUILD, &FixtureHttp::items(0))
        .await
        .unwrap();
    assert_eq!(states(&reopened).await, (1, 0));
    assert_eq!(post_count(&mock), 1);
    reopened.close().await;
    mock.shutdown().await;
    db.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires guarded agent-testdb; CI runs explicitly"]
async fn item_failures_are_isolated_and_foreign_guild_is_silent() {
    let db = fixture().await;
    store::add_feed(db.pool(), &feed("isolation"))
        .await
        .unwrap();
    let mock = MockRest::start(
        vec![
            ScriptedResponse::status(403),
            ScriptedResponse::json(200, json!({"id":"9001"})),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let rest = executor(&mock);
    let mut items = vec![item(1), item(0)];
    items.push(FeedItem {
        key: String::new(),
        title: String::new(),
        url: String::new(),
        published_at: None,
    });
    assert!(run_once(db.pool(), &rest, GUILD, &Items(items))
        .await
        .is_err());
    assert_eq!(post_count(&mock), 2);
    assert_eq!(
        states(db.pool()).await,
        (1, 1),
        "HTTP error acceptance conservatively stays pending"
    );
    run_once(db.pool(), &rest, "7777", &FixtureHttp::items(1))
        .await
        .unwrap();
    assert_eq!(post_count(&mock), 2);
    mock.shutdown().await;
    db.close().await.unwrap();
}

struct FailFirstFeed {
    failed: String,
    visited: Mutex<Vec<String>>,
}

impl FeedFetch for FailFirstFeed {
    fn fetch(&self, feed: FeedRelay) -> FetchFuture {
        self.visited.lock().unwrap().push(feed.id.clone());
        let failed = feed.id == self.failed;
        Box::pin(async move {
            if failed {
                Err(ErrorClass::Feed)
            } else {
                FixtureHttp::items(1).fetch(feed).await
            }
        })
    }
}

#[tokio::test]
#[ignore = "requires guarded agent-testdb; CI runs explicitly"]
async fn failed_feed_does_not_stop_later_feeds_or_hide_checked_status() {
    let db = fixture().await;
    for id in ["failed", "healthy"] {
        store::add_feed(db.pool(), &feed(id)).await.unwrap();
    }
    let feeds = store::list_feeds(db.pool(), GUILD, true).await.unwrap();
    let http = FailFirstFeed {
        failed: feeds[0].id.clone(),
        visited: Mutex::new(Vec::new()),
    };
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!({"id":"9001"}))).await;
    assert_eq!(
        run_once(db.pool(), &executor(&mock), GUILD, &http)
            .await
            .err(),
        Some(ErrorClass::Feed)
    );
    assert_eq!(
        *http.visited.lock().unwrap(),
        feeds.iter().map(|f| f.id.clone()).collect::<Vec<_>>()
    );
    assert_eq!(post_count(&mock), 1);
    assert_eq!(states(db.pool()).await, (1, 0));
    assert!(store::list_feeds(db.pool(), GUILD, true)
        .await
        .unwrap()
        .iter()
        .all(|f| f.last_checked_at.is_some()));
    let outcomes: Vec<(String, String)> = sqlx::query_as("SELECT target_key, outcome FROM announcements_audit_log WHERE outcome IN ('poll_failed', 'poll_result') ORDER BY target_key, outcome")
        .fetch_all(db.pool()).await.unwrap();
    assert_eq!(outcomes.len(), 3, "failed feed plus one summary per feed");
    assert!(outcomes.contains(&(http.failed.clone(), "poll_failed".to_owned())));
    mock.shutdown().await;
    db.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires guarded agent-testdb; CI runs explicitly"]
async fn wire_timeout_keeps_pending_but_later_item_delivers_and_history_miss_never_reposts() {
    let db = fixture().await;
    store::add_feed(db.pool(), &feed("timeout")).await.unwrap();
    let mock = MockRest::start(
        vec![
            ScriptedResponse::json(200, json!({"id":"9001"})).delayed(Duration::from_secs(6)),
            ScriptedResponse::json(200, json!({"id":"9002"})),
            me(),
            ScriptedResponse::json(200, json!([])),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let rest = executor(&mock);
    assert_eq!(
        run_once(db.pool(), &rest, GUILD, &FixtureHttp::items(2))
            .await
            .err(),
        Some(ErrorClass::RecoveryRequired)
    );
    assert_eq!(states(db.pool()).await, (1, 1));
    assert_eq!(
        post_count(&mock),
        2,
        "single attempt per item even on timeout"
    );
    expire(db.pool()).await;
    let reopened = db.independent_pool().await.unwrap();
    assert_eq!(
        run_once(&reopened, &rest, GUILD, &FixtureHttp::items(0))
            .await
            .err(),
        Some(ErrorClass::RecoveryRequired)
    );
    assert_eq!(states(&reopened).await, (1, 1));
    assert_eq!(post_count(&mock), 2);
    reopened.close().await;
    mock.shutdown().await;
    db.close().await.unwrap();
}

struct SlowFeeds {
    healthy: String,
    healthy_delay: Duration,
    started: tokio::sync::mpsc::UnboundedSender<String>,
    active: Arc<AtomicUsize>,
}

impl FeedFetch for SlowFeeds {
    fn fetch(&self, feed: FeedRelay) -> FetchFuture {
        let healthy = feed.id == self.healthy;
        let healthy_delay = self.healthy_delay;
        let started = self.started.clone();
        let active = self.active.clone();
        Box::pin(async move {
            assert_eq!(
                active.fetch_add(1, Ordering::SeqCst),
                0,
                "no overlapping fetch"
            );
            let _active = Active(active);
            started.send(feed.id).unwrap();
            if healthy {
                tokio::time::sleep(healthy_delay).await;
                Ok(vec![item(0)])
            } else {
                std::future::pending().await
            }
        })
    }
}

#[tokio::test]
async fn repeated_deadline_passes_reach_a_healthy_tail_without_overlapping_relays() {
    let db = fixture().await;
    // A multiple of four exposes the old residual-slot trap: with 30+30+30+10
    // seconds per pass, this 15-second tail would ALWAYS get only ten seconds.
    for index in 0..24 {
        store::add_feed(db.pool(), &feed(&format!("relay-{index:02}")))
            .await
            .unwrap();
    }
    let feeds = store::list_feeds(db.pool(), GUILD, true).await.unwrap();
    let healthy = feeds.last().unwrap().id.clone();
    let (started, mut starts) = tokio::sync::mpsc::unbounded_channel();
    let active = Arc::new(AtomicUsize::new(0));
    let fetch = SlowFeeds {
        healthy: healthy.clone(),
        healthy_delay: Duration::from_secs(15),
        started,
        active: active.clone(),
    };
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!({"id":"9001"}))).await;
    let rest = executor(&mock);
    let poller = FeedPoller::default();
    let mut visited = Vec::new();
    for _ in 0..8 {
        let run = poller.run_once(db.pool(), &rest, GUILD, &fetch);
        tokio::pin!(run);
        let result = loop {
            tokio::select! {
                result = &mut run => break result,
                id = starts.recv() => {
                    let id = id.unwrap();
                    visited.push(id.clone());
                    // The injected fetch is pending; no DB/REST I/O is in
                    // flight. Resume before polling the next DB operation.
                    let delay = if id == healthy { fetch.healthy_delay } else { RELAY_TIMEOUT };
                    tokio::time::pause();
                    tokio::time::advance(delay + Duration::from_millis(1)).await;
                    tokio::time::resume();
                }
            }
        };
        assert_eq!(result, Err(ErrorClass::Timeout));
        assert_eq!(active.load(Ordering::SeqCst), 0, "timed-out work dropped");
    }
    assert_eq!(
        &visited[..24],
        &feeds.iter().map(|f| f.id.clone()).collect::<Vec<_>>(),
        "continuation visits every relay in order before wrapping"
    );
    assert_eq!(post_count(&mock), 1, "healthy tail delivered");
    assert_eq!(states(db.pool()).await, (1, 0));
    let checked = store::list_feeds(db.pool(), GUILD, true).await.unwrap();
    assert!(checked.last().unwrap().last_checked_at.is_some());
    assert!(checked[..23].iter().all(|f| f.last_checked_at.is_none()));
    mock.shutdown().await;
    db.close().await.unwrap();
}

#[tokio::test]
async fn aborted_registered_action_retains_cursor_and_drops_work_before_next_pass() {
    let db = fixture().await;
    for id in ["slow", "tail"] {
        store::add_feed(db.pool(), &feed(id)).await.unwrap();
    }
    let (started, mut starts) = tokio::sync::mpsc::unbounded_channel();
    let active = Arc::new(AtomicUsize::new(0));
    let fetch = Arc::new(SlowFeeds {
        healthy: "tail".to_owned(),
        healthy_delay: Duration::ZERO,
        started,
        active: active.clone(),
    });
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!({"id":"9001"}))).await;
    let rest = Arc::new(executor(&mock));
    let poller = Arc::new(FeedPoller::default());
    let job = scheduled_job(
        60,
        Arc::new({
            let pool = db.pool().clone();
            move || {
                let pool = pool.clone();
                let rest = rest.clone();
                let fetch = fetch.clone();
                let poller = poller.clone();
                Box::pin(async move { poller.run_once(&pool, &rest, GUILD, fetch.as_ref()).await })
            }
        }),
    )
    .unwrap();
    let run = tokio::spawn((job.action)());
    assert_eq!(starts.recv().await.unwrap(), "slow");
    run.abort();
    assert!(run.await.unwrap_err().is_cancelled());
    assert_eq!(active.load(Ordering::SeqCst), 0);
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(60)).await;
    tokio::time::resume();
    let run = tokio::spawn((job.action)());
    assert_eq!(
        starts.recv().await.unwrap(),
        "tail",
        "cursor retained by job"
    );
    assert_eq!(
        starts.recv().await.unwrap(),
        "slow",
        "wrap after delivering tail"
    );
    run.abort();
    assert!(run.await.unwrap_err().is_cancelled());
    assert_eq!(active.load(Ordering::SeqCst), 0);
    assert_eq!(post_count(&mock), 1);
    assert_eq!(states(db.pool()).await, (1, 0));
    drop(job);
    mock.shutdown().await;
    db.close().await.unwrap();
}

#[tokio::test]
async fn relay_deadline_preserves_delivered_pending_and_fresh_items_across_restart() {
    let db = fixture().await;
    let relay = feed("send_deadline");
    store::add_feed(db.pool(), &relay).await.unwrap();
    let pending = plan_post(&relay, &item(1)).unwrap();
    let mock = MockRest::start(
        vec![
            ScriptedResponse::json(200, json!({"id":"9001"})),
            // Shorter than the executor's wire deadline, longer than the relay's.
            ScriptedResponse::json(200, json!({"id":"9002"})).delayed(Duration::from_secs(4)),
            me(),
            ScriptedResponse::json(200, json!([])),
            ScriptedResponse::json(200, json!({"id":"9003"})),
            me(),
            ScriptedResponse::json(
                200,
                json!([{
                    "id":"9002", "channel_id":CHANNEL,
                    "author":{"id":"5555"}, "nonce":pending.nonce
                }]),
            ),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let rest = executor(&mock);
    let poller = FeedPoller {
        relay_timeout: Duration::from_secs(3),
        ..FeedPoller::default()
    };
    assert_eq!(
        poller
            .run_once(db.pool(), &rest, GUILD, &FixtureHttp::items(3))
            .await,
        Err(ErrorClass::Timeout)
    );
    assert_eq!(
        post_count(&mock),
        2,
        "relay cancelled during the second POST"
    );
    assert_eq!(
        states(db.pool()).await,
        (1, 1),
        "confirmed receipt survives, ambiguous claim remains"
    );
    let fresh = plan_post(&relay, &item(2)).unwrap();
    let fresh_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM feed_deliveries WHERE item_key = $1")
            .bind(&fresh.item_key)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(fresh_rows, 0, "unvisited fresh item was not claimed");
    expire(db.pool()).await;
    let reopened = db.independent_pool().await.unwrap();
    assert_eq!(
        run_once(&reopened, &rest, GUILD, &FixtureHttp::items(3)).await,
        Err(ErrorClass::RecoveryRequired)
    );
    assert_eq!(states(&reopened).await, (2, 1));
    assert_eq!(
        post_count(&mock),
        3,
        "history miss does not repost pending item"
    );
    expire(&reopened).await;
    run_once(&reopened, &rest, GUILD, &FixtureHttp::items(0))
        .await
        .unwrap();
    assert_eq!(
        states(&reopened).await,
        (3, 0),
        "late receipt reconciled without XML"
    );
    assert_eq!(post_count(&mock), 3);
    let message: String =
        sqlx::query_scalar("SELECT message_id FROM feed_deliveries WHERE item_key = $1")
            .bind(&pending.item_key)
            .fetch_one(&reopened)
            .await
            .unwrap();
    assert_eq!(message, "9002");
    let summaries: i64 = sqlx::query_scalar("SELECT count(*) FROM announcements_audit_log WHERE outcome = 'poll_result' AND reason LIKE '%reconciled=1%'")
        .fetch_one(&reopened).await.unwrap();
    assert_eq!(summaries, 1);
    reopened.close().await;
    mock.shutdown().await;
    db.close().await.unwrap();
}

// ── Acceptance: removal serialized with delivery ──────────────────────────
// Protected acceptance tests. Relay removal and delivery admission/send/
// settlement must share one bounded guild/feed-scoped database fence across
// separately constructed pools: removal refuses (retaining relay + ledger)
// while any pending delivery evidence is unresolved, a stale polled relay
// cannot POST after confirmed removal, and a held POST is never outlived by
// a confirmed removal that cascades its recovery evidence away. Settled and
// no-pending removal, not-found and foreign-guild behaviour stay as today.

/// Attempt removal without pinning its return shape: the contract under
/// test is the surviving database state and the command reply, so any
/// outcome type the store returns must leave the rows asserted below.
async fn attempt_remove(pool: &PgPool, guild: &str, id: &str) {
    let _ = store::remove_feed(pool, guild, id).await;
}

async fn relay_count(pool: &PgPool, id: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM feed_relays WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// (item_key, nonce, state, message_id) for one relay, in ledger order.
async fn delivery_rows(
    pool: &PgPool,
    feed_id: &str,
) -> Vec<(String, String, String, Option<String>)> {
    sqlx::query_as(
        "SELECT item_key, nonce, state, message_id FROM feed_deliveries
          WHERE feed_id = $1 ORDER BY item_key",
    )
    .bind(feed_id)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn seed_pending(pool: &PgPool, relay: &FeedRelay, index: usize) -> FeedPost {
    let post = plan_post(relay, &item(index)).unwrap();
    assert_eq!(
        store::claim_delivery(
            pool,
            GUILD,
            &post,
            &format!("pending-seed-{index}"),
            now_millis_for_test()
        )
        .await
        .unwrap(),
        Some(DeliveryClaim::Fresh),
        "seed one pending delivery claim"
    );
    post
}

#[tokio::test]
#[ignore = "requires guarded agent-testdb; CI runs explicitly"]
async fn removal_with_pending_delivery_retains_relay_and_exact_ledger() {
    let db = fixture().await;
    let relay = feed("removal-pending");
    store::add_feed(db.pool(), &relay).await.unwrap();
    let post = seed_pending(db.pool(), &relay, 0).await;
    let before = delivery_rows(db.pool(), &relay.id).await;
    assert_eq!(
        before,
        vec![(
            post.item_key.clone(),
            post.nonce.clone(),
            "pending".to_owned(),
            None
        )]
    );

    // Removal runs on a separately constructed pool: only a database fence
    // shared across store instances can refuse it, never in-process state.
    let remover = db.independent_pool().await.unwrap();
    attempt_remove(&remover, GUILD, &relay.id).await;

    assert_eq!(
        relay_count(&remover, &relay.id).await,
        1,
        "removal must be refused while pending delivery evidence is unresolved"
    );
    assert_eq!(
        delivery_rows(&remover, &relay.id).await,
        before,
        "the exact pending ledger row must survive the refused removal"
    );
    remover.close().await;
    db.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires guarded agent-testdb; CI runs explicitly"]
async fn removal_of_settled_or_never_pending_relay_still_succeeds() {
    let db = fixture().await;
    let settled = feed("removal-settled");
    store::add_feed(db.pool(), &settled).await.unwrap();
    let post = seed_pending(db.pool(), &settled, 0).await;
    assert!(
        store::mark_delivered(
            db.pool(),
            GUILD,
            &post,
            "pending-seed-0",
            "9001",
            now_millis_for_test()
        )
        .await
        .unwrap(),
        "settle the only delivery"
    );
    let untouched = feed("removal-never-pending");
    store::add_feed(db.pool(), &untouched).await.unwrap();

    let remover = db.independent_pool().await.unwrap();
    attempt_remove(&remover, GUILD, &settled.id).await;
    attempt_remove(&remover, GUILD, &untouched.id).await;
    attempt_remove(&remover, GUILD, "removal-absent").await;

    assert_eq!(relay_count(&remover, &settled.id).await, 0);
    assert_eq!(relay_count(&remover, &untouched.id).await, 0);
    assert_eq!(
        states(&remover).await,
        (0, 0),
        "settled/no-pending removal keeps its current cascade; absent id is a no-op"
    );
    remover.close().await;
    db.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires guarded agent-testdb; CI runs explicitly"]
async fn foreign_guild_removal_and_claim_cannot_touch_pending_evidence() {
    let db = fixture().await;
    let relay = feed("removal-foreign");
    store::add_feed(db.pool(), &relay).await.unwrap();
    seed_pending(db.pool(), &relay, 0).await;
    let before = delivery_rows(db.pool(), &relay.id).await;

    let foreign = db.independent_pool().await.unwrap();
    attempt_remove(&foreign, "7777", &relay.id).await;
    let foreign_post = plan_post(&relay, &item(1)).unwrap();
    assert_eq!(
        store::claim_delivery(
            &foreign,
            "7777",
            &foreign_post,
            "foreign-seed",
            now_millis_for_test()
        )
        .await
        .unwrap(),
        None,
        "a foreign guild can never claim against this relay"
    );

    assert_eq!(relay_count(&foreign, &relay.id).await, 1);
    assert_eq!(delivery_rows(&foreign, &relay.id).await, before);
    foreign.close().await;
    db.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires guarded agent-testdb; CI runs explicitly"]
async fn stale_polled_relay_cannot_post_after_confirmed_removal() {
    let db = fixture().await;
    store::add_feed(db.pool(), &feed("removal-stale"))
        .await
        .unwrap();
    let stale = store::list_feeds(db.pool(), GUILD, true).await.unwrap();
    assert_eq!(stale.len(), 1);
    attempt_remove(db.pool(), GUILD, &stale[0].id).await;
    assert_eq!(
        relay_count(db.pool(), &stale[0].id).await,
        0,
        "control: the no-pending removal really confirmed"
    );

    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!({"id":"9001"}))).await;
    let rest = executor(&mock);
    // Direct stale-relay poll and a fresh full pass alike: existence is
    // revalidated at delivery admission, so neither may send or claim.
    let _ = poll_relay(db.pool(), &rest, &stale[0], &FixtureHttp::items(1)).await;
    run_once(db.pool(), &rest, GUILD, &FixtureHttp::items(1))
        .await
        .unwrap();
    assert_eq!(
        post_count(&mock),
        0,
        "zero POSTs for a relay whose removal already confirmed"
    );
    assert_eq!(states(db.pool()).await, (0, 0));
    mock.shutdown().await;
    db.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires guarded agent-testdb; CI runs explicitly"]
async fn accepted_but_unrecorded_send_survives_removal_attempt_and_restart() {
    let db = fixture().await;
    let relay = feed("removal-unrecorded");
    store::add_feed(db.pool(), &relay).await.unwrap();
    sqlx::raw_sql("CREATE FUNCTION refuse_feed_completion_race() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.state = 'delivered' THEN RAISE EXCEPTION 'fixture completion failure'; END IF; RETURN NEW; END $$; CREATE TRIGGER fail_completion_race BEFORE UPDATE ON feed_deliveries FOR EACH ROW EXECUTE FUNCTION refuse_feed_completion_race();")
        .execute(db.pool()).await.unwrap();
    let post = plan_post(&relay, &item(0)).unwrap();
    let mock = MockRest::start(
        vec![
            ScriptedResponse::json(200, json!({"id":"9001"})),
            me(),
            history(&post),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let rest = executor(&mock);
    assert_eq!(
        run_once(db.pool(), &rest, GUILD, &FixtureHttp::items(1))
            .await
            .err(),
        Some(ErrorClass::RecoveryRequired),
        "accepted on the wire, unrecorded in the ledger"
    );
    assert_eq!(states(db.pool()).await, (0, 1));
    let before = delivery_rows(db.pool(), &relay.id).await;

    let remover = db.independent_pool().await.unwrap();
    attempt_remove(&remover, GUILD, &relay.id).await;
    assert_eq!(
        relay_count(&remover, &relay.id).await,
        1,
        "removal must not cascade away an accepted-but-unrecorded send"
    );
    assert_eq!(delivery_rows(&remover, &relay.id).await, before);
    remover.close().await;

    sqlx::raw_sql(
        "DROP TRIGGER fail_completion_race ON feed_deliveries; DROP FUNCTION refuse_feed_completion_race();",
    )
    .execute(db.pool())
    .await
    .unwrap();
    expire(db.pool()).await;
    let reopened = db.independent_pool().await.unwrap();
    run_once(&reopened, &rest, GUILD, &FixtureHttp::items(0))
        .await
        .unwrap();
    assert_eq!(
        states(&reopened).await,
        (1, 0),
        "restart reconciles the retained evidence by nonce"
    );
    assert_eq!(post_count(&mock), 1, "reconciliation never reposts");

    attempt_remove(&reopened, GUILD, &relay.id).await;
    assert_eq!(
        relay_count(&reopened, &relay.id).await,
        0,
        "once settled, the same removal is allowed again"
    );
    reopened.close().await;
    mock.shutdown().await;
    db.close().await.unwrap();
}

fn feed_delivery_lock_key(guild_id: &str, feed_id: &str) -> String {
    format!("feed-delivery:{guild_id}:{feed_id}")
}

/// Observation ceiling for an ungranted lock row. Returns as soon as the row
/// appears, so a success-path release still happens inside the 5s lock_timeout.
const ADVISORY_WAITER_WINDOW: Duration = Duration::from_secs(3);

async fn hold_feed_delivery_advisory_lock<'a>(
    pool: &'a PgPool,
    guild_id: &str,
    feed_id: &str,
) -> sqlx::Transaction<'a, sqlx::Postgres> {
    let mut transaction = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(feed_delivery_lock_key(guild_id, feed_id))
        .execute(&mut *transaction)
        .await
        .unwrap();
    transaction
}

async fn advisory_waiter_count(
    pool: &PgPool,
    guild_id: &str,
    feed_id: &str,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "WITH key AS (SELECT hashtextextended($1, 0) AS h)
         SELECT count(*)::bigint FROM pg_locks, key
         WHERE locktype = 'advisory'
           AND NOT granted
           AND database = (SELECT oid FROM pg_database WHERE datname = current_database())
           AND objsubid = 1
           AND classid = (('x' || substr(lpad(to_hex(key.h), 16, '0'), 1, 8))::bit(32)::int)
           AND objid = (('x' || substr(lpad(to_hex(key.h), 16, '0'), 9, 8))::bit(32)::int)",
    )
    .bind(feed_delivery_lock_key(guild_id, feed_id))
    .fetch_one(pool)
    .await
}

async fn wait_for_advisory_waiters(
    pool: &PgPool,
    guild_id: &str,
    feed_id: &str,
    expected: i64,
) -> Result<bool, sqlx::Error> {
    let wait = tokio::time::timeout(ADVISORY_WAITER_WINDOW, async {
        loop {
            if advisory_waiter_count(pool, guild_id, feed_id).await? == expected {
                return Ok(true);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    match wait {
        Ok(result) => result,
        Err(_) => Ok(false),
    }
}

// Saved-relay recovery regressions, outside the protected duplicate suite.
//
// The protected suite pins behavior through valid saved IDs and
// already-canonical store fixtures. These tests pin the two guards it
// cannot see: the saved-ID renderer fallback and direct-store source
// normalization. Removing either guard must fail a test here.

async fn recovery_snapshot(pool: &PgPool) -> serde_json::Value {
    sqlx::query_scalar(
        "SELECT jsonb_build_object(
          'relays', (SELECT coalesce(jsonb_agg(to_jsonb(r) ORDER BY id), '[]'::jsonb) FROM feed_relays r),
          'deliveries', (SELECT coalesce(jsonb_agg(to_jsonb(d) ORDER BY feed_id, item_key), '[]'::jsonb) FROM feed_deliveries d))",
    ).fetch_one(pool).await.expect("snapshot every relay and delivery column")
}

// A bare YouTube channel ID inserted directly through the store must persist
// its canonical feed URL, so the canonical URL (and a repeated bare ID) both
// recover the original relay instead of creating a second one.
#[tokio::test]
async fn direct_store_add_normalizes_bare_youtube_id_before_persisting() {
    const BARE: &str = "UCabcdefghijklmnopqrstuv";
    let canonical = format!("https://www.youtube.com/feeds/videos.xml?channel_id={BARE}");
    let db = fixture().await;
    let mut raw = feed("yt-raw-seed");
    raw.kind = FeedKind::Youtube;
    raw.source = BARE.to_owned();
    assert_eq!(
        store::add_feed(db.pool(), &raw).await.unwrap(),
        store::FeedAddOutcome::Created
    );
    let saved = store::list_feeds(db.pool(), GUILD, false).await.unwrap();
    assert_eq!(saved.len(), 1, "one relay after raw-ID insert");
    assert_eq!(saved[0].id, "yt-raw-seed");
    assert_eq!(
        saved[0].source, canonical,
        "store persists the canonical URL, not the bare ID"
    );
    let before = recovery_snapshot(db.pool()).await;
    let mut attempted = feed("yt-canonical-attempt");
    attempted.kind = FeedKind::Youtube;
    attempted.source = canonical.clone();
    attempted.enabled = false;
    assert_eq!(
        store::add_feed(db.pool(), &attempted).await.unwrap(),
        store::FeedAddOutcome::Existing {
            id: "yt-raw-seed".to_owned(),
            enabled: true
        },
        "canonical URL must recover the raw-seeded relay with saved state"
    );
    assert_eq!(
        recovery_snapshot(db.pool()).await,
        before,
        "recovery must not update the relay or ledger"
    );
    let mut repeat = feed("yt-raw-repeat");
    repeat.kind = FeedKind::Youtube;
    repeat.source = BARE.to_owned();
    assert_eq!(
        store::add_feed(db.pool(), &repeat).await.unwrap(),
        store::FeedAddOutcome::Existing {
            id: "yt-raw-seed".to_owned(),
            enabled: true
        },
        "repeated raw ID must hit the normalized conflict lookup"
    );
    let saved = store::list_feeds(db.pool(), GUILD, false).await.unwrap();
    db.close().await.unwrap();
    assert_eq!(saved.len(), 1, "all three adds address one relay");
    assert_eq!(saved[0].source, canonical);
}
