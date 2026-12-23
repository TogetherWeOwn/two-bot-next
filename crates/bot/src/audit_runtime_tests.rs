//! Audit runtime acceptance (TOG-12240): env gating, the `audit_retry` sweep
//! against the migrated agent-testdb/CI Postgres fixture, an in-process
//! mirror double plus one loopback-REST pass through the real executor, job
//! metrics and log hygiene. No Discord endpoint, guild or token is contacted.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::json;
use two_bot_core::audit::{format_audit_event, AuditKind};
use two_bot_core::audit_mirror::{MirrorChannel, MirrorError, MirrorMessage, MirrorOverwrite};
use two_bot_core::audit_store::DeliveryState;
use two_bot_core::metrics::Metrics;
use two_bot_testsupport::TestDatabase;

use super::*;

const GUILD: &str = "18446744073709551615";
const AUDIT_CH: &str = "1111";
const VOICE_CH: &str = "2222";
const MOD_CH: &str = "3333";
const BOT: &str = "9999";
const OPERATOR: &str = "18446744073709551611";

fn vars(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

#[test]
fn malformed_destination_parks_invalid_config() {
    for bad in [
        "0",
        "-5",
        "+5",
        "012",
        " 5",
        "5 ",
        "abc",
        "18446744073709551616",
    ] {
        let input = vars(&[("DISCORD_MODERATION_LOG_CHANNEL_ID", bad)]);
        assert_eq!(resolve_channels(&input), Err("invalid_config"), "{bad:?}");
    }
    let mixed = vars(&[
        ("DISCORD_AUDIT_LOG_CHANNEL_ID", AUDIT_CH),
        ("DISCORD_VOICE_LOG_CHANNEL_ID", "voice"),
    ]);
    assert_eq!(resolve_channels(&mixed), Err("invalid_config"));
}

fn all_vars() -> HashMap<String, String> {
    vars(&[
        ("DISCORD_AUDIT_LOG_CHANNEL_ID", AUDIT_CH),
        ("DISCORD_VOICE_LOG_CHANNEL_ID", VOICE_CH),
        ("DISCORD_MODERATION_LOG_CHANNEL_ID", MOD_CH),
    ])
}

fn channels() -> AuditChannelIds {
    AuditChannelIds {
        audit: Some(AUDIT_CH.to_owned()),
        voice: Some(VOICE_CH.to_owned()),
        moderation: Some(MOD_CH.to_owned()),
    }
}

use two_bot_core::settings::{live_channel, SettingRow, SettingsSnapshot};

/// A runtime whose connector is never called: destination refresh is pure.
fn unconnected_runtime(deployment: HashMap<String, String>) -> AuditRuntime<ScriptMirror> {
    AuditRuntime::new(
        deployment,
        GUILD.to_owned(),
        Box::new(move || {
            Box::pin(async { Err::<Parts<ScriptMirror>, ErrorClass>(ErrorClass::Database) })
        }),
    )
    .unwrap()
}

#[test]
fn stored_destination_rows_move_the_live_mirror_without_restart() {
    let (mut writer, live) = live_channel();
    let runtime = unconnected_runtime(all_vars());
    assert_eq!(runtime.channels_for_test(), channels());

    writer.publish(&SettingsSnapshot {
        revision: 1,
        rows: vec![SettingRow {
            guild_id: GUILD.to_owned(),
            key: "DISCORD_AUDIT_LOG_CHANNEL_ID".to_owned(),
            value: json!("4444"),
            version: 1,
        }],
    });
    runtime.refresh_channels_with(Some(&live));
    let moved = runtime.channels_for_test();
    assert_eq!(moved.audit.as_deref(), Some("4444"));
    assert_eq!(moved.voice.as_deref(), Some(VOICE_CH));
    assert_eq!(moved.moderation.as_deref(), Some(MOD_CH));

    writer.publish(&SettingsSnapshot {
        revision: 2,
        rows: vec![],
    });
    runtime.refresh_channels_with(Some(&live));
    assert_eq!(runtime.channels_for_test(), channels());
}

#[test]
fn malformed_stored_destination_keeps_the_last_good() {
    let (mut writer, live) = live_channel();
    let runtime = unconnected_runtime(all_vars());

    writer.publish(&SettingsSnapshot {
        revision: 1,
        rows: vec![SettingRow {
            guild_id: GUILD.to_owned(),
            key: "DISCORD_VOICE_LOG_CHANNEL_ID".to_owned(),
            value: json!("not-a-snowflake"),
            version: 1,
        }],
    });
    runtime.refresh_channels_with(Some(&live));
    assert_eq!(
        runtime.channels_for_test(),
        channels(),
        "a malformed stored row must not move or park a running mirror"
    );
}

type PostResult = Result<String, MirrorError>;
type DocResult = Result<MirrorChannel, MirrorError>;
type PageResult = Result<Vec<MirrorMessage>, MirrorError>;

#[derive(Debug, Clone)]
struct Post {
    channel_id: String,
    content: String,
}

/// In-memory `AuditMirror`: scripted response queues (emptied queues fall
/// back to a private in-guild channel, an empty history page and an accepted
/// post), recorded posts, a call counter, and an optional operator pool that
/// engages the persistent halt during the next channel read — i.e. after the
/// row was claimed and before its POST.
#[derive(Clone, Default)]
struct ScriptMirror {
    posts: Arc<Mutex<Vec<Post>>>,
    post_script: Arc<Mutex<VecDeque<PostResult>>>,
    documents: Arc<Mutex<VecDeque<DocResult>>>,
    history: Arc<Mutex<VecDeque<PageResult>>>,
    calls: Arc<AtomicUsize>,
    halt_on_document: Arc<Mutex<Option<PgPool>>>,
}

impl ScriptMirror {
    fn posts(&self) -> Vec<Post> {
        self.posts.lock().unwrap().clone()
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn script_post(&self, result: PostResult) {
        self.post_script.lock().unwrap().push_back(result);
    }

    fn script_history(&self, page: Vec<MirrorMessage>) {
        self.history.lock().unwrap().push_back(Ok(page));
    }
}

fn private_document() -> MirrorChannel {
    MirrorChannel {
        guild_id: GUILD.to_owned(),
        everyone: Some(MirrorOverwrite {
            allow: "0".to_owned(),
            deny: "1024".to_owned(),
        }),
    }
}

impl AuditMirror for ScriptMirror {
    async fn post_mirror_checked<Fut, E>(
        &self,
        channel_id: &str,
        content: &str,
        _nonce: &str,
        authorize: Fut,
    ) -> Result<Result<String, MirrorError>, E>
    where
        Fut: std::future::Future<Output = Result<(), E>> + Send,
        E: Send,
    {
        self.calls.fetch_add(1, Ordering::SeqCst);
        authorize.await?;
        self.posts.lock().unwrap().push(Post {
            channel_id: channel_id.to_owned(),
            content: content.to_owned(),
        });
        Ok(self
            .post_script
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Ok("900000".to_owned())))
    }

    async fn channel_document(&self, _channel_id: &str) -> Result<MirrorChannel, MirrorError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let operator = self.halt_on_document.lock().unwrap().take();
        if let Some(pool) = operator {
            assert!(AuditStore::new(&pool).engage_halt(OPERATOR).await.unwrap());
        }
        self.documents
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Ok(private_document()))
    }

    async fn channel_history(
        &self,
        _channel_id: &str,
        _before: Option<&str>,
        _limit: u8,
    ) -> Result<Vec<MirrorMessage>, MirrorError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.history
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Ok(vec![]))
    }
}

fn event(entry: &str) -> AuditEvent {
    let mut e = AuditEvent::new(
        entry.to_owned(),
        AuditKind::MemberUpdate,
        GUILD.to_owned(),
        "2026-09-30T00:01:02.003Z".to_owned(),
    );
    e.actor_id = Some("18446744073709551614".to_owned());
    e.target_id = Some("18446744073709551613".to_owned());
    e.metadata_json = r#"{"nicknameChanged":true}"#.to_owned();
    e
}

fn marked(id: &str, event: &AuditEvent) -> MirrorMessage {
    MirrorMessage {
        id: id.to_owned(),
        author_id: BOT.to_owned(),
        content: format_audit_event(event),
    }
}

async fn database(test: &str) -> Option<TestDatabase> {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert!(
            std::env::var("GITHUB_ACTIONS").is_err(),
            "CI must supply the guarded test database"
        );
        eprintln!("SKIP {test}: TWO_TEST_DATABASE_URL is not set");
        return None;
    };
    Some(
        TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("create migrated agent-testdb fixture"),
    )
}

fn runtime(pool: &PgPool, mirror: &ScriptMirror) -> Arc<AuditRuntime<ScriptMirror>> {
    let (pool, mirror) = (pool.clone(), mirror.clone());
    Arc::new(
        AuditRuntime::new(
            all_vars(),
            GUILD.to_owned(),
            Box::new(move || {
                let parts = Parts {
                    pool: pool.clone(),
                    mirror: mirror.clone(),
                    bot_user_id: BOT.to_owned(),
                };
                Box::pin(async move { Ok(parts) })
            }),
        )
        .unwrap(),
    )
}

fn runtime_with_metrics(
    pool: &PgPool,
    mirror: &ScriptMirror,
    metrics: &'static Metrics,
) -> Arc<AuditRuntime<ScriptMirror>> {
    let (pool, mirror) = (pool.clone(), mirror.clone());
    Arc::new(
        AuditRuntime::with_metrics(
            all_vars(),
            GUILD.to_owned(),
            Box::new(move || {
                let parts = Parts {
                    pool: pool.clone(),
                    mirror: mirror.clone(),
                    bot_user_id: BOT.to_owned(),
                };
                Box::pin(async move { Ok(parts) })
            }),
            metrics,
        )
        .unwrap(),
    )
}

/// The exact `two_bot_audit_delivery_halt` series from an isolated registry.
/// Deleting the sweep's gauge write leaves the default 0, and inverting it
/// flips every expectation, so these asserts fail either way.
fn halt_gauge(metrics: &Metrics) -> String {
    metrics
        .render(None)
        .lines()
        .find(|line| line.starts_with("two_bot_audit_delivery_halt "))
        .expect("halt gauge in exposition")
        .to_owned()
}

async fn record(runtime: &AuditRuntime<ScriptMirror>, entry: &str) {
    assert_eq!(
        runtime.record(&event(entry)).await.unwrap(),
        RecordOutcome::Queued {
            mirror_channel_id: AUDIT_CH.to_owned()
        }
    );
}

async fn drained<M: AuditMirror + Clone>(
    runtime: &AuditRuntime<M>,
) -> Vec<(String, DeliverOutcome)> {
    match runtime.sweep().await.unwrap() {
        Sweep::Drained(report) => {
            assert!(
                report.failed.is_empty(),
                "store failures: {}",
                report.failed.len()
            );
            report.deliveries
        }
        Sweep::Halted => panic!("sweep unexpectedly halted"),
    }
}

fn delivered(entry: &str, message_id: &str) -> (String, DeliverOutcome) {
    (
        entry.to_owned(),
        DeliverOutcome::Delivered {
            message_id: message_id.to_owned(),
        },
    )
}

#[test]
fn halt_transitions_cover_engage_disengage_and_clear() {
    let runtime = unconnected_runtime(all_vars());
    assert_eq!(runtime.halted_for_test(), None);
    assert!(!runtime.note_halt(false));
    assert_eq!(runtime.halted_for_test(), Some(false));
    assert!(runtime.note_halt(true));
    assert_eq!(runtime.halted_for_test(), Some(true));
    assert!(runtime.note_halt(true));
    assert_eq!(runtime.halted_for_test(), Some(true));
    assert!(!runtime.note_halt(false));
    assert_eq!(runtime.halted_for_test(), Some(false));
    assert!(!runtime.note_halt(false));
    assert_eq!(runtime.halted_for_test(), Some(false));
    assert!(runtime.note_halt(true));
    assert_eq!(runtime.halted_for_test(), Some(true));
}

#[tokio::test]
async fn pending_row_is_delivered_exactly_once() {
    let Some(db) = database("pending_row_is_delivered_exactly_once").await else {
        return;
    };
    let mirror = ScriptMirror::default();
    let runtime = runtime(db.pool(), &mirror);
    record(&runtime, "once-1").await;

    assert_eq!(drained(&runtime).await, [delivered("once-1", "900000")]);
    let posts = mirror.posts();
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].channel_id, AUDIT_CH);
    assert_eq!(posts[0].content, format_audit_event(&event("once-1")));

    assert!(
        drained(&runtime).await.is_empty(),
        "a delivered row is never resent"
    );
    assert_eq!(mirror.posts().len(), 1);
    let row = AuditStore::new(db.pool())
        .get("once-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.state, DeliveryState::Delivered);
    assert_eq!(row.mirror_message_id.as_deref(), Some("900000"));
    db.close().await.unwrap();
}

#[tokio::test]
async fn halt_skips_sends_and_releases_held_claims() {
    let Some(db) = database("halt_skips_sends_and_releases_held_claims").await else {
        return;
    };
    let mirror = ScriptMirror::default();
    let metrics: &'static Metrics = Box::leak(Box::new(Metrics::default()));
    let runtime = runtime_with_metrics(db.pool(), &mirror, metrics);
    let operator = db.independent_pool().await.unwrap();
    record(&runtime, "halt-1").await;
    assert_eq!(runtime.halted_for_test(), None);

    *mirror.halt_on_document.lock().unwrap() = Some(operator.clone());
    assert_eq!(
        drained(&runtime).await,
        [("halt-1".to_owned(), DeliverOutcome::Held)]
    );
    assert!(mirror.posts().is_empty());
    assert_eq!(runtime.halted_for_test(), Some(false));
    assert_eq!(halt_gauge(metrics), "two_bot_audit_delivery_halt 0");
    let store = AuditStore::new(db.pool());
    let row = store.get("halt-1").await.unwrap().unwrap();
    assert_eq!(row.state, DeliveryState::Pending, "held claim released");
    assert_eq!(row.attempts, 0, "released unattempted");

    let calls = mirror.calls();
    assert!(matches!(runtime.sweep().await.unwrap(), Sweep::Halted));
    assert_eq!(mirror.calls(), calls, "no mirror traffic while halted");
    assert_eq!(runtime.halted_for_test(), Some(true));
    assert_eq!(halt_gauge(metrics), "two_bot_audit_delivery_halt 1");

    assert!(AuditStore::new(&operator).disengage_halt().await.unwrap());
    assert_eq!(drained(&runtime).await, [delivered("halt-1", "900000")]);
    assert_eq!(mirror.posts().len(), 1);
    assert_eq!(runtime.halted_for_test(), Some(false));
    assert_eq!(halt_gauge(metrics), "two_bot_audit_delivery_halt 0");
    operator.close().await;
    db.close().await.unwrap();
}

#[tokio::test]
async fn ambiguous_post_is_reconciled_without_a_resend() {
    let Some(db) = database("ambiguous_post_is_reconciled_without_a_resend").await else {
        return;
    };
    let mirror = ScriptMirror::default();
    let runtime = runtime(db.pool(), &mirror);
    record(&runtime, "amb-1").await;

    mirror.script_history(vec![MirrorMessage {
        id: "500".to_owned(),
        author_id: BOT.to_owned(),
        content: "older traffic".to_owned(),
    }]);
    mirror.script_post(Err(MirrorError::Uncertain("socket closed".to_owned())));
    assert_eq!(
        drained(&runtime).await,
        [("amb-1".to_owned(), DeliverOutcome::Ambiguous)]
    );
    assert_eq!(mirror.posts().len(), 1);
    let row = AuditStore::new(db.pool())
        .get("amb-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.search_before.as_deref(), Some("501"));

    mirror.script_history(vec![marked("777", &event("amb-1"))]);
    assert_eq!(
        drained(&runtime).await,
        [(
            "amb-1".to_owned(),
            DeliverOutcome::Reconciled {
                message_id: "777".to_owned()
            }
        )]
    );
    assert_eq!(mirror.posts().len(), 1, "no blind resend");
    let row = AuditStore::new(db.pool())
        .get("amb-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.state, DeliveryState::Delivered);
    assert_eq!(row.mirror_message_id.as_deref(), Some("777"));
    db.close().await.unwrap();
}

/// The current value of one `/metrics` sample line.
fn sample(text: &str, series: &str) -> Option<u64> {
    text.lines()
        .find_map(|line| line.strip_prefix(series)?.strip_prefix(' ')?.parse().ok())
}

async fn supervise_once<M: AuditMirror + Clone + 'static>(
    runtime: Arc<AuditRuntime<M>>,
) -> jobs::JobStatus {
    let status = jobs::statuses(&NAMES, false);
    let (stop, rx) = watch::channel(false);
    let job = retry_job(runtime, rx.clone(), Duration::ZERO);
    let task = tokio::spawn(jobs::supervise(vec![job], status.clone(), rx));
    let finished = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let current = status.read().await[JOB].clone();
            if current.last_success.is_some() || current.consecutive_failures > 0 {
                return current;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("audit_retry ran once");
    stop.send(true).unwrap();
    task.await.unwrap().unwrap();
    finished
}

#[tokio::test]
async fn unreachable_dependencies_fail_the_job_and_retry_next_sweep() {
    let connects = Arc::new(AtomicUsize::new(0));
    let counter = connects.clone();
    let runtime: Arc<AuditRuntime<ScriptMirror>> = Arc::new(
        AuditRuntime::new(
            all_vars(),
            GUILD.to_owned(),
            Box::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Err(ErrorClass::Database) })
            }),
        )
        .unwrap(),
    );

    let status = supervise_once(runtime.clone()).await;
    assert_eq!(status.last_error_class, Some(ErrorClass::Database));
    let text = two_bot_core::metrics::global().render(None);
    let series = r#"two_bot_job_runs_total{job="audit_retry",outcome="failure"}"#;
    assert!(
        sample(&text, series).is_some_and(|runs| runs >= 1),
        "{series}"
    );

    assert!(matches!(runtime.sweep().await, Err(ErrorClass::Database)));
    assert_eq!(
        connects.load(Ordering::SeqCst),
        2,
        "a failed connect is not cached"
    );
}

fn acceptance_row(key: &str, value: &str) -> SettingRow {
    SettingRow {
        guild_id: GUILD.to_owned(),
        key: key.to_owned(),
        value: json!(value),
        version: 1,
    }
}

/// Deterministic RED on the baseline: the settings writer republishes to live
/// readers when the row set changes even at an unchanged revision
/// (`changed` covers row count), so a refresh that skips solely because the
/// revision matches its cache strands the previous destinations under the
/// current revision, and every later current-publication call also skips.
/// The outcome contract requires that call to repair the destinations to the
/// currently published snapshot.
#[test]
fn acceptance_current_publication_refresh_repairs_destinations_at_reused_revision() {
    let (mut writer, live) = live_channel();
    let runtime = unconnected_runtime(all_vars());

    writer.publish(&SettingsSnapshot {
        revision: 7,
        rows: vec![acceptance_row("DISCORD_AUDIT_LOG_CHANNEL_ID", "4444")],
    });
    runtime.refresh_channels_with(Some(&live));
    assert_eq!(runtime.channels_for_test().audit.as_deref(), Some("4444"));

    writer.publish(&SettingsSnapshot {
        revision: 7,
        rows: vec![
            acceptance_row("DISCORD_AUDIT_LOG_CHANNEL_ID", "5555"),
            acceptance_row("DISCORD_VOICE_LOG_CHANNEL_ID", "6666"),
        ],
    });
    assert_eq!(live.revision(), 7);
    runtime.refresh_channels_with(Some(&live));
    let repaired = runtime.channels_for_test();
    assert_eq!(
        repaired.audit.as_deref(),
        Some("5555"),
        "a current-publication refresh must not skip needed repair when the \
         cached revision already matches"
    );
    assert_eq!(repaired.voice.as_deref(), Some("6666"));
    assert_eq!(repaired.moderation.as_deref(), Some(MOD_CH));

    writer.publish(&SettingsSnapshot {
        revision: 7,
        rows: vec![],
    });
    runtime.refresh_channels_with(Some(&live));
    assert_eq!(
        runtime.channels_for_test(),
        channels(),
        "deleting every stored row hands destinations back to deployment"
    );
}

/// Posts next to a lookup about the bot's servers. Everything is real except Discord: the
/// store, the permission check, the client and the send lane.
mod beside_a_lookup {
    use super::*;
    use crate::discord_test_common::{MockRest, ScriptedResponse};
    use serde_json::Value;
    use std::sync::atomic::AtomicBool;
    use two_bot_core::audit::delivery_nonce;
    use two_bot_core::audit_store::QuarantineReason;
    use two_bot_core::send_admission::PgSendAdmission;

    const TOKEN: &str = "audit-lookup-token";
    const LIST: &str = "/api/v10/users/@me/guilds?limit=200";

    type Hook = Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;

    /// The real client. `allowed` runs once a post has its permission.
    #[derive(Clone)]
    struct AtTheFence {
        discord: ActionExecutor,
        allowed: Hook,
    }

    impl AuditMirror for AtTheFence {
        async fn post_mirror_checked<Fut, E>(
            &self,
            channel_id: &str,
            content: &str,
            nonce: &str,
            authorize: Fut,
        ) -> Result<Result<String, MirrorError>, E>
        where
            Fut: std::future::Future<Output = Result<(), E>> + Send,
            E: Send,
        {
            let authorize = async {
                authorize.await?;
                (self.allowed)().await;
                Ok(())
            };
            self.discord
                .post_mirror_checked(channel_id, content, nonce, authorize)
                .await
        }

        async fn channel_document(&self, channel_id: &str) -> Result<MirrorChannel, MirrorError> {
            self.discord.channel_document(channel_id).await
        }

        async fn channel_history(
            &self,
            channel_id: &str,
            before: Option<&str>,
            limit: u8,
        ) -> Result<Vec<MirrorMessage>, MirrorError> {
            self.discord
                .channel_history(channel_id, before, limit)
                .await
        }
    }

    /// One event that waits for its post.
    struct Scene {
        db: TestDatabase,
        rest: Arc<MockRest>,
        runtime: AuditRuntime<AtTheFence>,
    }

    /// Discord keeps a post if `keeps`, and then answers with `answer`. It takes a second to
    /// list the bot's servers.
    async fn discord(keeps: bool, answer: ScriptedResponse) -> Arc<MockRest> {
        let channel = Mutex::new(Vec::<Value>::new());
        let rest = MockRest::with_responder(move |request| {
            let mut channel = channel.lock().unwrap();
            if request.path == LIST {
                return ScriptedResponse::json(200, json!([])).delayed(Duration::from_secs(1));
            }
            if request.method == "POST" {
                let sent: Value = serde_json::from_slice(&request.body).unwrap();
                if keeps {
                    let author = json!({"id": BOT});
                    let post = json!({"id": "900", "author": author, "content": sent["content"]});
                    channel.push(post);
                }
                return answer.clone();
            }
            if request.path.contains("/messages") {
                return ScriptedResponse::json(200, json!(*channel));
            }
            let private = json!([{"id": GUILD, "type": 0, "allow": "0", "deny": "1024"}]);
            let document =
                json!({"id": AUDIT_CH, "guild_id": GUILD, "permission_overwrites": private});
            ScriptedResponse::json(200, document)
        })
        .await;
        Arc::new(rest)
    }

    fn accepted() -> ScriptedResponse {
        ScriptedResponse::json(200, json!({"id": "900"}))
    }

    /// With `lookup`, a lookup takes the lane right after the first permission to post.
    async fn scene(test: &str, rest: Arc<MockRest>, lookup: bool) -> Option<Scene> {
        let db = database(test).await?;
        let client = || {
            let lane = PgSendAdmission::new(db.pool().clone(), TOKEN).unwrap();
            let rest = Some(rest.origin());
            ActionExecutor::with_admission(TOKEN.to_owned(), rest, Arc::new(lane)).unwrap()
        };
        let (lookups, wire, due) = (client(), Arc::clone(&rest), AtomicBool::new(lookup));
        let allowed: Hook = Arc::new(move || {
            let (lookups, wire) = (lookups.clone(), Arc::clone(&wire));
            let due = due.swap(false, Ordering::SeqCst);
            Box::pin(async move {
                if due {
                    tokio::spawn(async move { lookups.servers().await });
                    while !wire.requests().iter().any(|asked| asked.path == LIST) {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                }
            })
        });
        let (pool, discord) = (db.pool().clone(), client());
        let connect: Connect<AtTheFence> = Box::new(move || {
            let parts = Parts {
                pool: pool.clone(),
                mirror: AtTheFence {
                    discord: discord.clone(),
                    allowed: Arc::clone(&allowed),
                },
                bot_user_id: BOT.to_owned(),
            };
            Box::pin(async move { Ok(parts) })
        });
        let runtime = AuditRuntime::new(all_vars(), GUILD.to_owned(), connect).unwrap();
        runtime.record(&event("post-1")).await.unwrap();
        Some(Scene { db, rest, runtime })
    }

    impl Scene {
        async fn sweep(&self) -> Option<DeliverOutcome> {
            let mut swept = drained(&self.runtime).await;
            assert!(swept.len() < 2);
            swept.pop().map(|(_, outcome)| outcome)
        }

        /// The nonce of every post that reached Discord.
        fn posts(&self) -> Vec<Value> {
            let requests = self.rest.requests().into_iter();
            requests
                .filter(|request| request.method == "POST")
                .map(|request| serde_json::from_slice::<Value>(&request.body).unwrap())
                .map(|sent| sent["nonce"].clone())
                .collect()
        }

        async fn state(&self) -> (DeliveryState, Option<String>) {
            let store = AuditStore::new(self.db.pool());
            let row = store.get("post-1").await.unwrap().unwrap();
            (row.state, row.mirror_message_id)
        }

        /// An unclear answer keeps the lane for a minute. That minute passes.
        async fn lane_expires(&self) {
            sqlx::query("UPDATE discord_send_admission SET in_flight_since_ms = 0")
                .execute(self.db.pool())
                .await
                .unwrap();
        }

        async fn close(self) {
            self.db.close().await.unwrap();
        }
    }

    fn delivered() -> Option<DeliverOutcome> {
        let message_id = "900".to_owned();
        Some(DeliverOutcome::Delivered { message_id })
    }

    /// The lane refuses the post before anything is sent, so a later sweep sends it.
    #[tokio::test]
    async fn a_post_that_a_lookup_kept_from_the_lane_is_delivered_once() {
        let rest = discord(true, accepted()).await;
        let test = "a_post_that_a_lookup_kept_from_the_lane_is_delivered_once";
        let Some(scene) = scene(test, rest, true).await else {
            return;
        };
        let first = scene.sweep().await;
        assert_eq!(scene.posts().len(), 0, "the lane was taken");
        let outcomes = [first, scene.sweep().await, scene.sweep().await];
        assert_eq!(
            outcomes,
            [Some(DeliverOutcome::Rejected), delivered(), None]
        );
        assert_eq!(scene.posts(), [json!(delivery_nonce("post-1"))]);
        let done = (DeliveryState::Delivered, Some("900".to_owned()));
        assert_eq!(scene.state().await, done);
        scene.close().await;
    }

    /// The refused post needs a new permission. A halt in between stops it.
    #[tokio::test]
    async fn a_halt_after_the_refusal_stops_the_post() {
        let rest = discord(true, accepted()).await;
        let test = "a_halt_after_the_refusal_stops_the_post";
        let Some(scene) = scene(test, rest, true).await else {
            return;
        };
        assert_eq!(scene.sweep().await, Some(DeliverOutcome::Rejected));
        let store = AuditStore::new(scene.db.pool());
        assert!(store.engage_halt(OPERATOR).await.unwrap());
        assert!(matches!(
            scene.runtime.sweep().await.unwrap(),
            Sweep::Halted
        ));
        assert_eq!(scene.posts().len(), 0);
        assert!(store.disengage_halt().await.unwrap());
        assert_eq!(scene.sweep().await, delivered());
        assert_eq!(scene.posts().len(), 1);
        scene.close().await;
    }

    /// Control. Here the post did reach Discord, and nobody knows what became of it.
    #[tokio::test]
    async fn a_post_without_a_clear_answer_is_never_sent_again() {
        let silent = accepted().delayed(Duration::from_secs(60));
        let lost = DeliverOutcome::Quarantined(QuarantineReason::MarkerMissing);
        let message_id = "900".to_owned();
        let found = DeliverOutcome::Reconciled { message_id };
        for (case, keeps, answer, end) in [
            ("lost", false, ScriptedResponse::status(500), lost),
            ("kept", true, silent, found),
        ] {
            let rest = discord(keeps, answer).await;
            let test = "a_post_without_a_clear_answer_is_never_sent_again";
            let Some(scene) = scene(test, rest, false).await else {
                return;
            };
            assert_eq!(
                scene.sweep().await,
                Some(DeliverOutcome::Ambiguous),
                "{case}"
            );
            scene.lane_expires().await;
            assert_eq!(scene.sweep().await, Some(end), "{case}");
            assert_eq!(scene.sweep().await, None, "{case}");
            assert_eq!(scene.posts().len(), 1, "{case}: sent once");
            scene.close().await;
        }
    }
}
