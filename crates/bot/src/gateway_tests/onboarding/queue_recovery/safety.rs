//! Members whom the bot does not know join, write and get banned while it is
//! stopped, and in the same pause an operator erases somebody or brings a backup
//! back. The bot cannot tell them from the erased member, so it does not record
//! them. The server still needs its protection: the raid alert, automod and
//! containment. All recording is on in these tests.

use std::collections::HashSet;

use two_bot_core::containment_store::ContainmentStore;
use two_bot_core::funnel::now_millis_for_test;
use two_bot_cutover::parse::date_to_snowflake;

use crate::gateway::{DispatchCapture, ShardState};
use crate::{automod_gateway, containment_runtime, join_risk_runtime, raid_runtime};

use super::departures::{
    join_and_wait, members_before_the_pause, mentions, message, on_record, Benches, Pause, ERASED,
    ERASURE_AND_BACKUPS, NEWCOMER, STAYS,
};
use super::lost_session::start_after;
use super::restart::saved;
use super::*;

const STAFF: &str = "400000000000000014";
const OWEN: &str = "400000000000000015";
const FORBIDDEN: &str = "a forbidden word";
/// Another bot that moderates. The record does not name it.
const OTHER_BOT: u64 = MEMBER + 50;

fn is_staging() -> bool {
    server().to_string() == TWO_STAGING_GUILD_ID
}

/// What the staff channel got, and what else the bot did to protect the server.
#[derive(Debug, Default, PartialEq)]
struct Protection {
    alerts: Vec<String>,
    deleted: Vec<String>,
    timed_out: Vec<String>,
    roles_taken: Vec<String>,
}

/// One start with all protection that this server's role gets. Discord sends what
/// the bot missed, and the bot stops when it has done everything about it.
async fn protects_after(bench: &Bench, missed: &[Value]) -> Protection {
    protects_while(bench, missed, None, async {}).await
}

/// [`protects_after`] with a send lane for automod, on which something happens
/// `meanwhile`.
async fn protects_while(
    bench: &Bench,
    missed: &[Value],
    lane: Option<Arc<SharedLane>>,
    meanwhile: impl Future<Output = ()>,
) -> Protection {
    let already = bench.mock.requests().len();
    let mut ws = gateway(true).await;
    sqlx::query("UPDATE gateway_sessions SET resume_url = $1")
        .bind(&ws.mock.url)
        .execute(bench.db.pool())
        .await
        .unwrap();
    let vars = HashMap::from(
        [
            ("TWO_AUTOMOD", "1"),
            ("TWO_AUTOMOD_ENFORCE", "1"),
            ("TWO_AUTOMOD_BAD_WORDS", "forbidden"),
            ("TWO_OWEN_USER_ID", OWEN),
            ("TWO_ANTI_NUKE", "1"),
            ("TWO_ANTI_NUKE_DRY_RUN", "0"),
            ("DISCORD_STAFF_ALERT_CHANNEL_ID", STAFF),
        ]
        .map(|(key, value)| (key.to_owned(), value.to_owned())),
    );
    let pool = || bench.db.pool().clone();
    let executor = || ActionExecutor::with_proxy(TOKEN.into(), Some(bench.mock.origin())).unwrap();
    let onboarding = bench.runtime(executor());
    let store = bench.store();
    let session = load_boot_session(&store).await.unwrap();
    let shard = transport::test_shard(session.as_ref(), &ws.mock.url, None).unwrap();
    let pipeline = Arc::new(build_pipeline(store.milestones().await.unwrap(), None));

    let settings = raid_runtime::StoreSettings::new(pool(), server(), vars.clone());
    let (raid, worker) = raid_runtime::start(server(), settings, executor());
    pipeline.set_join_observer(raid);
    let mut workers = vec![worker];
    let fences = join_risk_runtime::AntiNukeFences::from_vars(&vars, server());
    assert_eq!(fences.enabled, is_staging());
    if fences.enabled {
        let (containment, worker) = containment_runtime::start(
            server(),
            containment_runtime::StoreSettings::new(pool(), server(), vars.clone()),
            ContainmentStore::from_pool(pool()),
            executor(),
            HashSet::new(),
            HashSet::new(),
            fences.armed,
        );
        pipeline.set_audit_entry_observer(containment);
        workers.push(worker);
    }
    let resolved = automod_gateway::resolve(&vars, server()).unwrap().unwrap();
    let automod = match lane.clone() {
        Some(lane) => {
            ActionExecutor::with_admission(TOKEN.into(), Some(bench.mock.origin()), lane).unwrap()
        }
        None => executor(),
    };
    let automod = automod_gateway::build(resolved, pool(), automod);

    let state = Arc::new(RwLock::new(GatewayState::Armed));
    let mut recording = ShardState::from(state.clone());
    recording.capture_guild = Some(twilight_model::id::Id::new(server()));
    recording.lifecycle_guild = recording.capture_guild;
    recording.guild_dispatch_capture = DispatchCapture::all(server());
    let task = tokio::spawn(run_shard(
        shard,
        pipeline.clone(),
        recording,
        store,
        None,
        Some(Arc::new(onboarding)),
        None,
        Some(Arc::clone(&automod)),
        None,
        std::future::pending(),
    ));
    let runner = Runner {
        task,
        pipeline,
        state,
    };
    assert_eq!(ws.mock.authentication().await["op"], 6);
    for event in missed {
        if event["t"] == "MESSAGE_CREATE" {
            // Automod reads a message again before it deletes it.
            let message = event["d"].clone();
            bench.world().messages.insert(event_id(event), message);
        }
        ws.send(event.clone()).await;
    }
    let last = missed.last().unwrap()["s"].as_u64().unwrap() + 1;
    ws.send(resumed(last)).await;
    tokio::join!(saved(bench, last), meanwhile);
    while bench.open_jobs().await > 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    runner.stop().await;
    // As at a stop of the bot. Without the lane its background task cannot finish anything.
    let grace = if lane.is_some_and(|lane| lane.held.load(Ordering::SeqCst)) {
        Duration::ZERO
    } else {
        automod_gateway::PROCESS_MAX
    };
    automod.finish(grace).await;
    // Nothing is queued for them any more, so they end when their work is done.
    for worker in workers {
        worker.await.unwrap();
    }

    let mut protection = Protection::default();
    for request in &bench.mock.requests()[already..] {
        let path = request.path.strip_prefix("/api/v10").unwrap();
        let last = path.rsplit('/').next().unwrap().to_owned();
        match request.method.as_str() {
            "POST" if path == format!("/channels/{STAFF}/messages") => {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                let pings = body["allowed_mentions"].as_object().unwrap();
                assert_eq!(pings["parse"], json!([]));
                let named = pings.values().filter_map(Value::as_array).flatten();
                assert_eq!(named.count(), 0, "it pings nobody");
                let text = body["content"].as_str().unwrap();
                protection.alerts.push(text.to_owned());
            }
            "DELETE" if path.contains("/messages/") => protection.deleted.push(last),
            "DELETE" => protection.roles_taken.push(path.to_owned()),
            "PATCH" if path.contains("/members/") => protection.timed_out.push(last),
            _ => {}
        }
    }
    protection
}

/// Every table that has `text` anywhere in a row.
async fn tables_with(bench: &Bench, text: &str) -> Vec<String> {
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT format('%I.%I', schemaname, tablename) FROM pg_tables
         WHERE schemaname NOT IN ('pg_catalog', 'information_schema') ORDER BY 1",
    )
    .fetch_all(bench.db.pool())
    .await
    .unwrap();
    assert!(tables.len() > 100, "{}", tables.len());
    let mut found = Vec::new();
    for table in tables {
        let statement =
            format!("SELECT EXISTS(SELECT FROM {table} AS one WHERE strpos(one::text, $1) > 0)");
        let has: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(statement))
            .bind(text)
            .fetch_one(bench.db.pool())
            .await
            .unwrap();
        if has {
            found.push(table);
        }
    }
    found
}

/// Neither the people nor what Discord calls their messages and audit entries.
async fn nothing_about(bench: &Bench, ids: impl IntoIterator<Item = String>) {
    for id in ids {
        let tables = tables_with(bench, &id).await;
        assert!(tables.is_empty(), "{id} is in {tables:?}");
    }
}

fn event_id(event: &Value) -> String {
    event["d"]["id"].as_str().unwrap().to_owned()
}

/// Run `scenario` with one record before the pause and one after it, and what the
/// first missed event is.
async fn in_every_pause(pauses: &[Pause], scenario: impl AsyncFn(Pause, &Bench, u64)) {
    for &pause in pauses {
        eprintln!("{pause:?}");
        let benches = Benches::new(pause).await;
        let bench = &benches.bench;
        let result = bounded_by(Duration::from_secs(60), async {
            members_before_the_pause(benches.before()).await;
            let first = benches.before().sequence().await + 1;
            pause.happens(benches.before(), bench).await;
            scenario(pause, bench, first).await;
        })
        .await;
        benches.finish(result).await;
    }
}

/// Eight accounts join within a second. Staff get one alert. It lists the accounts
/// after a normal restart, and has only their number if one of them may be the
/// erased member.
#[tokio::test]
async fn onboarding_queue_raid_in_the_pause_alerts_staff() {
    in_every_pause(&[Pause::Restart], async |_, bench, first| {
        let (accounts, missed) = raid(bench, first);
        let protection = protects_after(bench, &missed).await;
        let [alert] = protection.alerts.as_slice() else {
            panic!("{protection:?}");
        };
        assert!(alert.contains(&accounts[0].to_string()), "{alert}");
        assert_eq!(bench.recorded("member_join").await[3..], accounts);
    })
    .await;
    in_every_pause(&ERASURE_AND_BACKUPS, async |pause, bench, first| {
        let (accounts, missed) = raid(bench, first);
        let before = bench.welcomed();
        let protection = protects_after(bench, &missed).await;
        let [alert] = protection.alerts.as_slice() else {
            panic!("{pause:?}: {protection:?}");
        };
        assert!(alert.contains("5 accounts joined"), "{alert}");
        for account in &accounts {
            assert!(!alert.contains(&account.to_string()), "{alert}");
        }
        assert_eq!(bench.welcomed(), before, "{pause:?}: no welcome");
        nothing_about(bench, accounts.iter().map(u64::to_string)).await;
    })
    .await;
}

fn raid(bench: &Bench, first: u64) -> (Vec<u64>, Vec<Value>) {
    let now = now_millis_for_test();
    (0..8)
        .map(|n| {
            let (account, at) = (NEWCOMER + n, now + n as i64);
            bench.world().here.insert(account, at);
            (account, join(first + n, account, at))
        })
        .unzip()
}

/// Accounts on record come back in the same burst as accounts that the bot must not
/// record. The alert has the number of all of them, names nobody and says why.
#[tokio::test]
async fn onboarding_queue_mixed_raid_in_the_pause_names_nobody() {
    in_every_pause(&[Pause::Erasure], async |_, bench, first| {
        let now = now_millis_for_test();
        let known = [MEMBER, STAYS];
        let accounts: Vec<_> = known.into_iter().chain(NEWCOMER..NEWCOMER + 3).collect();
        let missed: Vec<_> = std::iter::zip(0.., &accounts)
            .map(|(n, &account)| {
                bench.world().here.insert(account, now + n as i64);
                join(first + n, account, now + n as i64)
            })
            .collect();
        let protection = protects_after(bench, &missed).await;
        let [alert] = protection.alerts.as_slice() else {
            panic!("{protection:?}");
        };
        assert!(alert.contains("5 accounts joined"), "{alert}");
        assert!(alert.contains("Some accounts were not recorded"), "{alert}");
        for account in &accounts {
            assert!(!alert.contains(&account.to_string()), "{alert}");
        }
        nothing_about(bench, accounts[2..].iter().map(u64::to_string)).await;
        for member in known {
            assert!(mentions(bench, member).await > 0, "{member} is on record");
        }
    })
    .await;
}

/// Two joins are no raid, and nobody is counted twice.
#[tokio::test]
async fn onboarding_queue_few_joins_in_the_pause_alert_nobody() {
    in_every_pause(&[Pause::Erasure], async |_, bench, first| {
        let now = now_millis_for_test();
        let missed: Vec<_> = (0..8)
            .map(|n| join(first + n, NEWCOMER + n % 2, now + n as i64))
            .collect();
        let protection = protects_after(bench, &missed).await;
        assert_eq!(protection, Protection::default());
    })
    .await;
}

fn says(seq: u64, author: u64, content: &str) -> Value {
    let mut event = message(seq, author);
    event["d"]["content"] = content.into();
    event
}

fn user(member: u64) -> Value {
    json!({"id":member.to_string(),"username":"mock-member","discriminator":"0","bot":false,
        "avatar":null,"public_flags":0})
}

async fn violations(bench: &Bench) -> Vec<(String, i32)> {
    sqlx::query_as("SELECT user_id, violation_count FROM automod_violations ORDER BY user_id")
        .fetch_all(bench.db.pool())
        .await
        .unwrap()
}

/// Automod checks a message that names somebody who is not on record as any other.
/// It stores only the violations of an author who is. In production it is off.
#[tokio::test]
async fn onboarding_queue_automod_checks_what_the_bot_must_not_record() {
    in_every_pause(&ERASURE_AND_BACKUPS, async |pause, bench, first| {
        let now = now_millis_for_test();
        for (member, at) in [(STAYS, JOINED_AT), (NEWCOMER, now), (ERASED, now)] {
            bench.world().here.insert(member, at);
        }
        let mut mention = says(first + 1, STAYS, FORBIDDEN);
        mention["d"]["mentions"] = json!([user(NEWCOMER)]);
        let mut reply = says(first + 2, STAYS, FORBIDDEN);
        reply["d"]["type"] = 19.into();
        reply["d"]["referenced_message"] = says(0, ERASED, "hello")["d"].clone();
        let mut edited = says(first + 7, NEWCOMER, FORBIDDEN);
        edited["d"]["edited_timestamp"] = joined_at_wire(now).into();
        let edit = json!({"op":0,"s":first + 7,"t":"MESSAGE_UPDATE","d":{
            "id":edited["d"]["id"],"channel_id":"12","guild_id":server().to_string(),
            "content":FORBIDDEN}});
        bench
            .world()
            .messages
            .insert(event_id(&edited), edited["d"].clone());
        let mut harmless = says(first + 8, STAYS, "hello");
        harmless["d"]["mentions"] = json!([user(NEWCOMER)]);
        let missed = [
            says(first, STAYS, FORBIDDEN),
            mention,
            reply,
            says(first + 3, NEWCOMER, "hello"),
            says(first + 4, NEWCOMER, FORBIDDEN),
            says(first + 5, ERASED, FORBIDDEN),
            says(first + 6, NEWCOMER, FORBIDDEN),
            edit,
            harmless,
        ];
        let protection = protects_after(bench, &missed).await;

        // A backup brings the erased member back, so they are on record.
        let erased = pause == Pause::Erasure;
        let mut expected = Protection::default();
        let mut stored = vec![];
        if is_staging() {
            let broke_a_rule = [0, 1, 2, 4, 5, 6, 7];
            expected.deleted = broke_a_rule.map(|n: usize| event_id(&missed[n])).into();
            // The third violation of one author.
            expected.timed_out = vec![STAYS.to_string(), NEWCOMER.to_string()];
            stored = vec![(ERASED.to_string(), 1), (STAYS.to_string(), 3)];
            stored.retain(|(author, _)| !erased || *author != ERASED.to_string());
        }
        assert_eq!(protection, expected, "{pause:?}");
        assert_eq!(violations(bench).await, stored, "{pause:?}");
        let mut unknown = vec![NEWCOMER.to_string()];
        unknown.extend([3, 4, 6, 7, 8].map(|n: usize| event_id(&missed[n])));
        if erased {
            unknown.extend([ERASED.to_string(), event_id(&missed[5])]);
        }
        nothing_about(bench, unknown).await;
    })
    .await;
}

fn edits(seq: u64, author: u64, content: &str) -> (Value, Value) {
    let mut edited = says(seq, author, content);
    edited["d"]["edited_timestamp"] = joined_at_wire(now_millis_for_test()).into();
    let edit = json!({"op":0,"s":seq,"t":"MESSAGE_UPDATE","d":{
        "id":edited["d"]["id"],"channel_id":"12","guild_id":server().to_string(),
        "content":content}});
    (edited, edit)
}

async fn claimed(bench: &Bench) -> Vec<String> {
    sqlx::query_scalar("SELECT message_id FROM automod_delivery_claims ORDER BY message_id")
        .fetch_all(bench.db.pool())
        .await
        .unwrap()
}

/// Another call has the send lane when automod gets to messages of an erased member.
/// Automod waits with them in memory and does not save their position, so Discord sends
/// them again after a crash. No later start finds them, however long the lane is busy.
#[tokio::test]
async fn onboarding_queue_automod_waits_for_the_lane_with_an_erased_member_in_memory() {
    for gets_the_lane in [true, false] {
        in_every_pause(&[Pause::Erasure], async |_, bench, first| {
            let now = now_millis_for_test();
            for (member, at) in [(STAYS, JOINED_AT), (ERASED, now)] {
                bench.world().here.insert(member, at);
            }
            let (edited, edit) = edits(first + 2, ERASED, FORBIDDEN);
            bench
                .world()
                .messages
                .insert(event_id(&edited), edited["d"].clone());
            let missed = [
                says(first, STAYS, "hello"),
                says(first + 1, ERASED, FORBIDDEN),
                edit,
                says(first + 3, STAYS, FORBIDDEN),
            ];
            let ids = missed.each_ref().map(event_id);
            let lane = Arc::new(SharedLane {
                key: TokenKey::for_bot_token(TOKEN).unwrap(),
                attempts: AtomicUsize::new(0),
                busy: 0..0,
                held: AtomicBool::new(true),
                pause_at: usize::MAX,
                reached: tokio::sync::Notify::new(),
                resume: tokio::sync::Notify::new(),
            });
            let meanwhile = async {
                if !is_staging() {
                    return;
                }
                while lane.attempts.load(Ordering::SeqCst) < 20 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                assert_eq!(bench.sequence().await, first, "it is not saved yet");
                assert_eq!(claimed(bench).await, ids[..1]);
                lane.held.store(!gets_the_lane, Ordering::SeqCst);
            };
            let protection =
                protects_while(bench, &missed, Some(Arc::clone(&lane)), meanwhile).await;

            let store = two_bot_core::automod_store::AutomodStore::new(bench.db.pool().clone());
            let left = store.waiting_matches(&server().to_string()).await.unwrap();
            let left: Vec<_> = left.into_iter().map(|left| left.key.message_id).collect();
            let mut expected = Protection::default();
            if is_staging() {
                assert_eq!(claimed(bench).await, [ids[0].clone(), ids[3].clone()]);
            }
            if is_staging() && gets_the_lane {
                expected.deleted = ids[1..].to_vec();
                assert_eq!(violations(bench).await, [(STAYS.to_string(), 1)]);
            }
            if is_staging() && !gets_the_lane {
                assert_eq!(left, ids[3..], "only the message that is on record");
            } else {
                assert!(left.is_empty(), "{left:?}");
            }
            assert_eq!(protection, expected);
            let erased = ERASED.to_string();
            nothing_about(bench, [erased, ids[1].clone(), ids[2].clone()]).await;
        })
        .await;
    }
}

/// A repeat breaks a rule, also when one of the equal messages names somebody who is not
/// on record. The claim store keeps when the earlier ones came, but not that one.
#[tokio::test]
async fn onboarding_queue_automod_does_not_store_when_an_unrecorded_copy_came() {
    in_every_pause(&[Pause::Erasure], async |_, bench, first| {
        bench.world().here.insert(STAYS, JOINED_AT);
        let mut missed = [first, first + 1, first + 2].map(|seq| says(seq, STAYS, "same words"));
        missed[0]["d"]["mentions"] = json!([user(NEWCOMER)]);
        let protection = protects_after(bench, &missed).await;
        let ids = missed.each_ref().map(event_id);
        let stored: Vec<(String, i32)> = sqlx::query_as(
            "SELECT message_id, cardinality(matched_earlier_copies_ms)
             FROM automod_delivery_claims WHERE matched_filter IS NOT NULL",
        )
        .fetch_all(bench.db.pool())
        .await
        .unwrap();
        let mut expected = Protection::default();
        if is_staging() {
            expected.deleted = ids[2..].to_vec();
            assert_eq!(stored, [(ids[2].clone(), 1)]);
        } else {
            assert!(stored.is_empty(), "{stored:?}");
        }
        assert_eq!(protection, expected);
        nothing_about(bench, [NEWCOMER.to_string(), ids[0].clone()]).await;
    })
    .await;
}

#[tokio::test]
async fn onboarding_queue_automod_keeps_a_repeat_across_a_gap() {
    in_every_pause(&[Pause::Erasure], async |_, bench, first| {
        bench.world().here.insert(STAYS, JOINED_AT);
        let mut missed =
            [first, first + 1, first + 2, first + 3].map(|seq| says(seq, STAYS, "same words"));
        missed[2] = says(first + 2, STAYS, "unrelated");
        missed[0]["d"]["mentions"] = json!([user(NEWCOMER)]);
        let protection = protects_after(bench, &missed).await;
        let ids = missed.each_ref().map(event_id);
        let stored: Vec<(String, i32)> = sqlx::query_as(
            "SELECT message_id, cardinality(matched_earlier_copies_ms)
             FROM automod_delivery_claims WHERE matched_filter IS NOT NULL",
        )
        .fetch_all(bench.db.pool())
        .await
        .unwrap();
        let mut expected = Protection::default();
        if is_staging() {
            assert_eq!(violations(bench).await, [(STAYS.to_string(), 1)]);
            expected.deleted = ids[3..].to_vec();
            assert_eq!(stored, [(ids[3].clone(), 1)]);
        } else {
            assert!(stored.is_empty(), "{stored:?}");
        }
        assert_eq!(protection, expected);
        nothing_about(bench, [NEWCOMER.to_string(), ids[0].clone()]).await;
    })
    .await;
}

fn bans(seq: u64, by: u64, target: u64) -> Value {
    let id: u64 = date_to_snowflake(now_millis_for_test() as u64)
        .parse()
        .unwrap();
    json!({"op":0,"s":seq,"t":"GUILD_AUDIT_LOG_ENTRY_CREATE","d":{
        "id":(id + seq).to_string(),"guild_id":server().to_string(),"action_type":22,
        "user_id":by.to_string(),"target_id":target.to_string(),"reason":"mock reason"}})
}

/// A moderator bans many accounts, and so does another bot. Containment takes the
/// roles from both. Its alert names the moderator, who is on record, and nobody else.
/// In production it is off.
#[tokio::test]
async fn onboarding_queue_containment_counts_what_the_bot_must_not_record() {
    in_every_pause(&ERASURE_AND_BACKUPS, async |pause, bench, first| {
        let now = now_millis_for_test();
        for member in [STAYS, OTHER_BOT] {
            bench.world().here.insert(member, now);
            bench.world().roles.insert(member, MODERATOR_ROLE);
        }
        let known = 2;
        let mut missed: Vec<_> = (0..6)
            .map(|n| (first + n, if n < known { MEMBER } else { NEWCOMER + n }))
            .map(|(seq, target)| bans(seq, STAYS, target))
            .collect();
        missed.extend((6..12).map(|n| bans(first + n, OTHER_BOT, NEWCOMER + n)));
        let protection = protects_after(bench, &missed).await;

        let recorded: i64 = sqlx::query_scalar("SELECT count(*) FROM containment_events")
            .fetch_one(bench.db.pool())
            .await
            .unwrap();
        if is_staging() {
            let [moderator, other] = protection.alerts.as_slice() else {
                panic!("{pause:?}: {protection:?}");
            };
            assert!(moderator.contains("heat 5/5"), "{moderator}");
            assert!(
                moderator.contains(&format!("Executor: `{STAYS}`")),
                "{moderator}"
            );
            assert!(other.contains("Executor: `unknown`"), "{other}");
            for alert in [moderator, other] {
                assert!(alert.contains("target: `unknown`"), "{alert}");
                assert!(!alert.contains(&OTHER_BOT.to_string()), "{alert}");
                for n in 0..12 {
                    assert!(!alert.contains(&(NEWCOMER + n).to_string()), "{alert}");
                }
            }
            let roles = [STAYS, OTHER_BOT].map(|member| {
                let server = server();
                format!("/guilds/{server}/members/{member}/roles/{MODERATOR_ROLE}")
            });
            assert_eq!(protection.roles_taken, roles, "{pause:?}");
            assert_eq!(recorded, known as i64);
        } else {
            assert_eq!(protection, Protection::default());
            assert_eq!(recorded, 0);
        }
        nothing_about(bench, [OTHER_BOT.to_string()]).await;
        nothing_about(bench, (known..12).map(|n| (NEWCOMER + n).to_string())).await;
        nothing_about(bench, missed[known as usize..].iter().map(event_id)).await;
    })
    .await;
}

async fn opt_out(bench: &Bench, member: u64) {
    let db = CutoverDb::from_pool(bench.db.pool().clone());
    let (guild, member) = (server().to_string(), member.to_string());
    opt_out_member(&db, &guild, &member, "queue-recovery-test")
        .await
        .unwrap();
}

/// A member opts out and is erased. Only the opt-out stays, so that nothing new is
/// recorded about them. In the pause they join, write, get kicked and banned, and
/// leave. The moderator who does it is on record, and also bans [`MEMBER`], who is
/// too. Containment counts everything, and the bot stores only the ban of [`MEMBER`].
#[tokio::test]
async fn onboarding_queue_opted_out_member_who_was_erased_does_not_come_back() {
    in_every_pause(&[Pause::Restart], async |_, bench, first| {
        let erased = ERASED.to_string();
        opt_out(bench, ERASED).await;
        bench.erase(ERASED).await;
        let only_the_opt_out = ["public.privacy_opt_out_audit", "public.privacy_opt_outs"];
        assert_eq!(tables_with(bench, &erased).await, only_the_opt_out);

        let now = now_millis_for_test();
        bench.world().here.insert(STAYS, now);
        bench.world().roles.insert(STAYS, MODERATOR_ROLE);
        let mut kick = bans(first + 5, STAYS, ERASED);
        kick["d"]["action_type"] = 20.into();
        let missed = [
            join(first, ERASED, now),
            says(first + 1, ERASED, FORBIDDEN),
            bans(first + 2, STAYS, MEMBER),
            bans(first + 3, STAYS, ERASED),
            bans(first + 4, STAYS, ERASED),
            kick,
            bans(first + 6, STAYS, ERASED),
            bans(first + 7, ERASED, MEMBER),
            left(first + 8, ERASED),
        ];
        let before = (bench.welcomed(), bench.goodbyes());
        let protection = protects_after(bench, &missed).await;

        assert_eq!(tables_with(bench, &erased).await, only_the_opt_out);
        let passed_over = [1, 3, 4, 5, 6, 7].map(|n: usize| event_id(&missed[n]));
        nothing_about(bench, passed_over).await;
        assert_eq!((bench.welcomed(), bench.goodbyes()), before);
        let control = tables_with(bench, &event_id(&missed[2])).await;
        if is_staging() {
            assert_eq!(control, ["public.containment_events", "public.event_store"]);
            let [alert] = protection.alerts.as_slice() else {
                panic!("{protection:?}");
            };
            assert!(alert.contains("heat 5/5"), "{alert}");
            assert!(alert.contains(&format!("Executor: `{STAYS}`")), "{alert}");
            assert!(alert.contains("target: `unknown`"), "{alert}");
            assert!(!alert.contains(&erased), "{alert}");
            assert_eq!(protection.deleted, [event_id(&missed[1])]);
            assert_eq!(protection.roles_taken.len(), 1, "{protection:?}");
        } else {
            assert_eq!(control, ["public.event_store"]);
            assert_eq!(protection, Protection::default());
        }
    })
    .await;
}

/// A member who uses music opts out. In the pause somebody else is erased, and a
/// moderator kicks the member. Their music goes because they left. Who was kicked is
/// not recorded, because the bot cannot tell them from an erased member.
#[tokio::test]
async fn onboarding_queue_kick_of_an_opted_out_member_only_deletes_their_music() {
    in_every_pause(&[Pause::Erasure], async |_, bench, first| {
        opt_out(bench, MEMBER).await;
        assert_eq!(on_record(bench, MEMBER).await["music settings"], 1);
        bench.world().here.remove(&MEMBER);
        let mut kick = bans(first, STAYS, MEMBER);
        kick["d"]["action_type"] = 20.into();
        let missed = [kick, left(first + 1, MEMBER)];
        let before = bench.goodbyes();
        assert_eq!(
            protects_after(bench, &missed).await,
            Protection::default(),
            "one kick is no attack"
        );
        assert_eq!(on_record(bench, MEMBER).await["music settings"], 0);
        assert_eq!(mentions(bench, MEMBER).await, 0);
        nothing_about(bench, [event_id(&missed[0])]).await;
        assert_eq!(bench.goodbyes(), before);
    })
    .await;
}

/// The whole record without what differs between two runs of the same history: the
/// times, the IDs that the database gives and the address of the mock gateway.
async fn whole_record(bench: &Bench) -> Vec<(String, Vec<Value>)> {
    fn settle(value: &mut Value) {
        match value {
            Value::String(text) => {
                let is_time = text.starts_with("20") && text.contains(':');
                let is_uuid = text.len() == 36 && text.matches('-').count() == 4;
                if is_time || is_uuid || text.starts_with("ws://") {
                    *text = "varies".into();
                } else if let Some(at) = text.find(":member_join:20") {
                    text.truncate(at);
                } else if let Ok(mut inner @ Value::Object(_)) = serde_json::from_str(text) {
                    settle(&mut inner);
                    *value = inner;
                }
            }
            Value::Number(number) if number.as_i64().is_some_and(|n| n > 1_000_000_000_000) => {
                *value = "varies".into();
            }
            Value::Array(items) => items.iter_mut().for_each(settle),
            Value::Object(fields) => fields.values_mut().for_each(settle),
            _ => {}
        }
    }
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT format('%I.%I', schemaname, tablename) FROM pg_tables
         WHERE schemaname NOT IN ('pg_catalog', 'information_schema') ORDER BY 1",
    )
    .fetch_all(bench.db.pool())
    .await
    .unwrap();
    let mut record = Vec::new();
    for table in tables {
        let statement = format!("SELECT to_jsonb(one) FROM {table} AS one ORDER BY one::text");
        let mut rows: Vec<Value> = sqlx::query_scalar(sqlx::AssertSqlSafe(statement))
            .fetch_all(bench.db.pool())
            .await
            .unwrap();
        rows.iter_mut().for_each(settle);
        rows.sort_by_key(Value::to_string);
        record.push((table, rows));
    }
    record
}

/// A digest of each erased member, with the time. They keep erased Steam links and
/// music from coming back, and may not be used for anything else.
const ERASURE_FENCES: [&str; 2] = [
    "public.music_member_erasure_fences",
    "public.steam_member_erasure_fences",
];

/// Why the bot passes over a newcomer of the pause. In one history the member was
/// here, came back in the pause and was then erased. In the other one they join in
/// the pause for the first time, and somebody else was erased. Discord sends the same
/// events after both, and the record differs only in the [`ERASURE_FENCES`]. So
/// nothing that the bot may use here tells the newcomer from the erased member.
#[tokio::test]
async fn onboarding_queue_only_the_fences_tell_an_erased_member_from_a_newcomer() {
    let mut records = Vec::new();
    for erased in [ERASED, NEWCOMER] {
        let bench = Bench::new().await;
        let result = bounded_by(Duration::from_secs(60), async {
            let (ws, runner) = bench.start().await;
            for member in [MEMBER, erased, STAYS] {
                join_and_wait(&bench, &ws, member).await;
            }
            runner.stop().await;
            bench.erase(erased).await;
            nothing_about(&bench, [ERASED.to_string(), NEWCOMER.to_string()]).await;
            records.push(whole_record(&bench).await);
            let since = now_millis_for_test();
            bench.world().here.insert(ERASED, since);
            let first = bench.sequence().await + 1;
            let (_ws, runner) = start_after(&bench, &[join(first, ERASED, since)]).await;
            assert_eq!(mentions(&bench, ERASED).await, 0);
            runner.stop().await;
        })
        .await;
        bench.finish(result).await;
    }
    let [with_the_erased, with_the_newcomer] = records.try_into().unwrap();
    let differ: Vec<_> = std::iter::zip(with_the_erased, with_the_newcomer)
        .filter(|(left, right)| left != right)
        .collect();
    let tables: Vec<_> = differ.iter().map(|(left, _)| left.0.as_str()).collect();
    assert_eq!(tables, ERASURE_FENCES, "{differ:?}");
}
