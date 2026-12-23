//! A lost gateway session. Discord does not replay what happened until the next
//! one, so the member may have left and come back unseen.

use two_bot_core::funnel::now_millis_for_test;

use super::restart::{delete_member, joins, leaves, next_start_sends_nothing_more, saved};
use super::*;

const NEXT_SESSION: &str = "next-session";

/// What became of the session in which the bot recorded the join.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Session {
    /// The bot restarted and resumed it.
    Resumed,
    /// The bot restarted too late to resume it.
    TooOld,
    /// Discord ended it while the bot ran.
    Refused,
}

/// One process. It resumes a saved session on one socket, and begins a new one
/// on the other.
async fn run(bench: &Bench, resume: &str, identify: &str) -> Runner {
    sqlx::query("UPDATE gateway_sessions SET resume_url = $1")
        .bind(resume)
        .execute(bench.db.pool())
        .await
        .unwrap();
    let executor = ActionExecutor::with_proxy(TOKEN.into(), Some(bench.mock.origin())).unwrap();
    let runtime = bench.runtime(executor);
    let store = bench.store();
    let saved = load_boot_session(&store).await.unwrap();
    let shard = transport::test_shard(saved.as_ref(), identify, None).unwrap();
    let pipeline = Arc::new(build_pipeline(store.milestones().await.unwrap(), None));
    let state = Arc::new(RwLock::new(GatewayState::Armed));
    let task = tokio::spawn(run_shard(
        shard,
        pipeline.clone(),
        state.clone(),
        store,
        None,
        Some(Arc::new(runtime)),
        None,
        None,
        None,
        std::future::pending(),
    ));
    Runner {
        task,
        pipeline,
        state,
    }
}

/// The server as Discord describes it when a session begins. Discord may leave
/// members out.
pub(super) fn snapshot(seq: u64, member_since: Option<i64>) -> Value {
    let server = include_str!("../../../../tests/fixtures/voice_guild.json")
        .replace("\"100\"", &format!("\"{}\"", server()));
    let mut server: Value = serde_json::from_str(&server).unwrap();
    if let Some(joined_at) = member_since {
        let member = json!({
            "user":{"id":MEMBER.to_string(),"username":"mock-member","discriminator":"0","bot":false},
            "roles":[],"deaf":false,"mute":false,"flags":0,"joined_at":joined_at_wire(joined_at)
        });
        server["members"].as_array_mut().unwrap().push(member);
    }
    json!({"op":0,"s":seq,"t":"GUILD_CREATE","d":server})
}

/// Wait until the bot saved the snapshot that begins the next session.
async fn in_the_next_session(bench: &Bench) {
    while !bench
        .store()
        .load()
        .await
        .unwrap()
        .is_some_and(|saved| saved.session_id == NEXT_SESSION && saved.sequence == 2)
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The saved session is too old to resume at the next start.
pub(super) async fn wait_too_long(bench: &Bench) {
    sqlx::query("UPDATE gateway_sessions SET updated_at = updated_at - interval '16 minutes'")
        .execute(bench.db.pool())
        .await
        .unwrap();
}

/// Begin the next session, with a server that lists the member or does not.
async fn begin_the_next_session(bench: &Bench, ws: &GatewayFixture, member_since: Option<i64>) {
    let mut begins = ready(&ws.mock.url, NEXT_SESSION);
    begins["d"]["guilds"] = json!([{"id":server().to_string(),"unavailable":true}]);
    ws.send(begins).await;
    ws.send(snapshot(2, member_since)).await;
    in_the_next_session(bench).await;
}

/// One start after the bot was away. Discord replays what the bot `missed` if it
/// resumes its session, and describes the server as it is now if it begins a new
/// one. Returns when the queue is empty.
pub(super) async fn start_after(bench: &Bench, missed: &[Value]) -> (GatewayFixture, Runner) {
    let mut ws = gateway(true).await;
    let runner = run(bench, &ws.mock.url, &ws.mock.url).await;
    let auth = ws.mock.authentication().await;
    if auth["op"] == 6 {
        for event in missed {
            ws.send(event.clone()).await;
        }
        let last = auth["d"]["seq"].as_u64().unwrap() + missed.len() as u64 + 1;
        ws.send(resumed(last)).await;
        saved(bench, last).await;
    } else {
        let member_since = bench.world().here.get(&MEMBER).copied();
        begin_the_next_session(bench, &ws, member_since).await;
    }
    while bench.open_jobs().await > 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    (ws, runner)
}

/// A member joins after a deletion, with a time from Discord. The session ends.
/// If `rejoins`, the member leaves and joins again before the next one, and the
/// bot hears nothing of it. Then the bot sees the member leave. Returns what
/// the bot had to go on, and the goodbyes that Discord got.
async fn leave_after(session: Session, rejoins: bool, listed: bool) -> Value {
    let bench = Bench::new().await;
    let mut seen = Value::Null;
    let result = bounded(async {
        delete_member(&bench, "400000000000000000").await;
        let first = now_millis_for_test() + 1;
        bench.world().here.insert(MEMBER, first);
        let (mut old, mut next) = (gateway(true).await, gateway(true).await);
        let runner = run(&bench, &old.mock.url, &next.mock.url).await;
        assert_eq!(old.mock.authentication().await["op"], 6);
        old.send(join(2, MEMBER, first)).await;
        assert_eq!(bench.settled(2).await, ("completed".into(), 1));

        let running = if session == Session::Refused {
            Some(runner)
        } else {
            runner.stop().await;
            None
        };
        let mut latest = first;
        if rejoins {
            latest = now_millis_for_test();
            assert!(latest > first);
            bench.world().here.insert(MEMBER, latest);
        }
        let runner = if let Some(runner) = running {
            old.send(json!({"op":9,"d":false})).await;
            runner
        } else {
            if session == Session::TooOld {
                wait_too_long(&bench).await;
            }
            run(&bench, &next.mock.url, &next.mock.url).await
        };
        let op = next.mock.authentication().await["op"].clone();
        if session == Session::Resumed {
            assert_eq!(op, 6);
        } else {
            assert_eq!(op, 2);
            begin_the_next_session(&bench, &next, listed.then_some(latest)).await;
        }

        let cache = runner.pipeline.cache();
        let memory = cache
            .member(Id::new(server()), Id::new(MEMBER))
            .and_then(|member| member.joined_at())
            .map(|at| match at.as_micros() / 1000 {
                at if at == first => "first join",
                at if at == latest => "latest join",
                _ => "another time",
            });
        bench.world().here.remove(&MEMBER);
        next.send(left(3, MEMBER)).await;
        assert_eq!(bench.settled(3).await, ("completed".into(), 1));
        runner.stop().await;

        let record: Value = sqlx::query_scalar(
            "SELECT jsonb_build_object(
                 'joined_at', CASE (extract(epoch FROM joined_at) * 1000)::bigint
                     WHEN $1 THEN 'first join' WHEN $2 THEN 'latest join'
                     ELSE 'another time' END,
                 'left', left_at IS NOT NULL,
                 'events', (SELECT jsonb_agg(event_type ORDER BY id) FROM events))
             FROM members WHERE member_id = $3",
        )
        .bind(first)
        .bind(latest)
        .bind(MEMBER.to_string())
        .fetch_one(bench.db.pool())
        .await
        .unwrap();
        seen = json!({"memory": memory, "record": record, "goodbyes": bench.goodbyes()});
    })
    .await;
    bench.finish(result).await;
    seen
}

/// Whether the member stayed or came back unseen, the bot sees the same. So it
/// sends nothing.
async fn a_lost_session_ends_the_proof(session: Session) {
    let stayed = leave_after(session, false, false).await;
    let rejoined = leave_after(session, true, false).await;
    assert_eq!(rejoined, stayed, "{session:?}");
    assert_eq!(rejoined["record"]["joined_at"], "first join");
    assert_eq!(rejoined["memory"], Value::Null, "{session:?}");
    assert_eq!(rejoined["goodbyes"], 0, "{session:?}");
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_resumed_session_keeps_the_proof() {
    let seen = leave_after(Session::Resumed, false, false).await;
    assert_eq!(seen["memory"], Value::Null);
    assert_eq!(seen["goodbyes"], 1);
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_session_too_old_to_resume_ends_the_proof() {
    a_lost_session_ends_the_proof(Session::TooOld).await;
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_session_that_discord_refuses_ends_the_proof() {
    a_lost_session_ends_the_proof(Session::Refused).await;
}

/// Then the bot knows the stay that ends, and does not need the record.
#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_member_listed_in_the_next_session_gets_a_goodbye() {
    for session in [Session::TooOld, Session::Refused] {
        let seen = leave_after(session, true, true).await;
        assert_eq!(seen["memory"], "latest join", "{session:?}");
        assert_eq!(seen["record"]["joined_at"], "first join", "{session:?}");
        assert_eq!(seen["goodbyes"], 1, "{session:?}");
    }
}

/// The first restart loses the session. The second one resumes the next
/// session, and that does not bring the proof back. A new join does.
#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_restart_after_a_lost_session_does_not_bring_the_proof_back() {
    let bench = Bench::new().await;
    let result = bounded(async {
        delete_member(&bench, "400000000000000000").await;
        let (ws, runner) = bench.start().await;
        joins(&bench, &ws).await;
        runner.stop().await;

        wait_too_long(&bench).await;
        let mut next = gateway(true).await;
        let runner = run(&bench, &next.mock.url, &next.mock.url).await;
        assert_eq!(next.mock.authentication().await["op"], 2);
        begin_the_next_session(&bench, &next, None).await;
        runner.stop().await;

        let (ws, runner) = bench.start().await;
        assert_eq!(leaves(&bench, &ws).await, 0);
        joins(&bench, &ws).await;
        runner.stop().await;
        let (ws, runner) = bench.start().await;
        assert_eq!(leaves(&bench, &ws).await, 1, "a new join has its own proof");
        runner.stop().await;
        next_start_sends_nothing_more(&bench).await;
    })
    .await;
    bench.finish(result).await;
}

/// What happens while a goodbye with proof waits in the queue.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Meanwhile {
    /// The stay had ended before, so nothing about it can be missing.
    TheSessionIsLost,
    OptedOutAndBackIn,
    DeletedAgain,
}

/// Discord refuses the goodbye, and the bot stops. If the bot `restarts` during
/// the stay, the proof comes from the record, else from memory. Returns how many
/// more goodbyes Discord gets.
async fn goodbyes_from_the_queue(restarts: bool, meanwhile: Meanwhile) -> usize {
    let bench = Bench::new().await;
    let mut sent = 0;
    let result = bounded(async {
        delete_member(&bench, "400000000000000000").await;
        let (mut ws, mut runner) = bench.start().await;
        joins(&bench, &ws).await;
        if restarts {
            runner.stop().await;
            (ws, runner) = bench.start().await;
        }

        bench.world().refuse_posts = true;
        let seq = bench.sequence().await + 1;
        bench.world().here.remove(&MEMBER);
        ws.send(left(seq, MEMBER)).await;
        let reason = failure(runner).await;
        assert!(
            reason.contains("onboarding worker failed (discord)"),
            "{reason}"
        );
        drop(ws);
        bench.world().refuse_posts = false;
        let refused = bench.goodbyes();
        assert_eq!(refused, 1);

        match meanwhile {
            Meanwhile::TheSessionIsLost => wait_too_long(&bench).await,
            Meanwhile::OptedOutAndBackIn => bench.opt_out_and_back_in(MEMBER).await,
            Meanwhile::DeletedAgain => delete_member(&bench, "400000000000000001").await,
        }
        if meanwhile == Meanwhile::TheSessionIsLost {
            let mut next = gateway(true).await;
            let runner = run(&bench, &next.mock.url, &next.mock.url).await;
            assert_eq!(next.mock.authentication().await["op"], 2);
            begin_the_next_session(&bench, &next, None).await;
            assert_eq!(bench.settled(seq).await, ("completed".into(), 2));
            runner.stop().await;
        } else {
            let (ws, runner) = bench.start().await;
            ws.send(resumed(seq + 1)).await;
            saved(&bench, seq + 1).await;
            while bench.open_jobs().await > 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            runner.stop().await;
        }
        sent = bench.goodbyes() - refused;
        next_start_sends_nothing_more(&bench).await;
    })
    .await;
    bench.finish(result).await;
    sent
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_queued_goodbye_keeps_its_proof_when_the_session_is_lost() {
    let sent = goodbyes_from_the_queue(true, Meanwhile::TheSessionIsLost).await;
    assert_eq!(sent, 1);
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_queued_goodbye_is_not_sent_after_an_opt_out_or_a_deletion() {
    for meanwhile in [Meanwhile::OptedOutAndBackIn, Meanwhile::DeletedAgain] {
        let sent = goodbyes_from_the_queue(false, meanwhile).await;
        assert_eq!(sent, 0, "{meanwhile:?}");
    }
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_opt_out_or_deletion_ends_the_proof_that_a_restart_kept() {
    for meanwhile in [Meanwhile::OptedOutAndBackIn, Meanwhile::DeletedAgain] {
        let sent = goodbyes_from_the_queue(true, meanwhile).await;
        assert_eq!(sent, 0, "{meanwhile:?}");
    }
}
