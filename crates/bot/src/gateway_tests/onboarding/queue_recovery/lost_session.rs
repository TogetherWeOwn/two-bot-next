//! A lost gateway session. Discord does not replay what happened until the next
//! one, so the member may have left and come back unseen.

use two_bot_core::funnel::now_millis_for_test;
use two_bot_discord::LevelingRuntime;

use crate::gateway::ShardState;

use super::erasure::{opens_the_picker, rules};
use super::restart::{delete_member, joins, leaves, next_start_sends_nothing_more, saved};
use super::*;

const NEXT_SESSION: &str = "next-session";
/// Discord has sent join times this far apart for one join.
const WITHIN_A_SECOND: i64 = 400;
const A_MINUTE: i64 = 60_000;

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
pub(super) async fn run(bench: &Bench, resume: &str, identify: &str) -> Runner {
    let executor = ActionExecutor::with_proxy(TOKEN.into(), Some(bench.mock.origin())).unwrap();
    run_with(
        bench,
        bench.runtime(executor),
        None,
        resume,
        identify,
        |_, _| {},
    )
    .await
}

/// `record` can turn on what the bot records beside the queue.
pub(super) async fn run_with(
    bench: &Bench,
    runtime: OnboardingRuntime,
    leveling: Option<LevelingRuntime>,
    resume: &str,
    identify: &str,
    record: impl FnOnce(&GatewaySessionStore, &mut ShardState),
) -> Runner {
    sqlx::query("UPDATE gateway_sessions SET resume_url = $1 WHERE shard_id = 0")
        .bind(resume)
        .execute(bench.db.pool())
        .await
        .unwrap();
    let store = bench.store();
    let saved = load_boot_session(&store).await.unwrap();
    let shard = transport::test_shard(saved.as_ref(), identify, None).unwrap();
    let pipeline = Arc::new(build_pipeline(store.milestones().await.unwrap(), leveling));
    let state = Arc::new(RwLock::new(GatewayState::Armed));
    let mut recording = ShardState::from(state.clone());
    record(&store, &mut recording);
    let task = tokio::spawn(run_shard(
        shard,
        pipeline.clone(),
        recording,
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
    in_session(bench, NEXT_SESSION).await;
}

pub(super) async fn in_session(bench: &Bench, session: &str) {
    while !bench
        .store()
        .load()
        .await
        .unwrap()
        .is_some_and(|saved| saved.session_id == session && saved.sequence == 2)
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
    describe_the_next_session(ws, member_since).await;
    in_the_next_session(bench).await;
}

async fn describe_the_next_session(ws: &GatewayFixture, member_since: Option<i64>) {
    describe_session(ws, NEXT_SESSION, member_since).await;
}

pub(super) async fn describe_session(
    ws: &GatewayFixture,
    session: &str,
    member_since: Option<i64>,
) {
    let mut begins = ready(&ws.mock.url, session);
    begins["d"]["guilds"] = json!([{"id":server().to_string(),"unavailable":true}]);
    ws.send(begins).await;
    ws.send(snapshot(2, member_since)).await;
}

/// One start after the bot was away. Discord replays what the bot `missed` if it
/// resumes its session, and describes the server as it is now if it begins a new
/// one. The bot does both if it could not trust the saved position. Returns when the
/// queue is empty.
pub(super) async fn start_after(bench: &Bench, missed: &[Value]) -> (GatewayFixture, Runner) {
    let trusted: Option<bool> = sqlx::query_scalar(
        "SELECT verified_checkpoint IN (session_id || ':' || seq, session_id || ':' || seq || ' gap')
         FROM gateway_sessions",
    )
    .fetch_optional(bench.db.pool())
    .await
    .unwrap()
    .flatten();
    let (mut ws, mut next) = (gateway(true).await, gateway(true).await);
    let runner = run(bench, &ws.mock.url, &next.mock.url).await;
    let auth = tokio::select! {
        auth = ws.mock.authentication() => auth,
        auth = next.mock.authentication() => auth,
    };
    let resumes = auth["op"] == 6;
    if resumes {
        for event in missed {
            ws.send(event.clone()).await;
        }
        let last = auth["d"]["seq"].as_u64().unwrap() + missed.len() as u64 + 1;
        ws.send(resumed(last)).await;
        saved(bench, last).await;
    }
    if resumes && trusted == Some(true) {
        next = ws;
    } else {
        if resumes {
            assert_eq!(next.mock.authentication().await["op"], 2);
        }
        let member_since = bench.world().here.get(&MEMBER).copied();
        // A test can come here more than once, and Discord never uses a name again.
        let session = format!("session-from-{}", now_millis_for_test());
        describe_session(&next, &session, member_since).await;
        in_session(bench, &session).await;
    }
    while bench.open_jobs().await > 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    (next, runner)
}

/// The session of the running bot ends. The member may be in another stay by then,
/// and the bot hears nothing of it. The next session lists them if `listed`.
async fn change_session(
    bench: &Bench,
    session: Session,
    (old, runner): (&GatewayFixture, Runner),
    next: &mut GatewayFixture,
    here_since: i64,
    listed: bool,
) -> Runner {
    let running = if session == Session::Refused {
        Some(runner)
    } else {
        runner.stop().await;
        None
    };
    bench.world().here.insert(MEMBER, here_since);
    let runner = if let Some(runner) = running {
        old.send(json!({"op":9,"d":false})).await;
        runner
    } else {
        if session == Session::TooOld {
            wait_too_long(bench).await;
        }
        run(bench, &next.mock.url, &next.mock.url).await
    };
    let op = next.mock.authentication().await["op"].clone();
    if session == Session::Resumed {
        assert_eq!(op, 6);
    } else {
        assert_eq!(op, 2);
        begin_the_next_session(bench, next, listed.then_some(here_since)).await;
    }
    runner
}

/// A member joins, with a time from Discord, and the session ends. If `rejoins`,
/// they are in another stay by then. Then the bot sees them leave. Returns what
/// the bot had to go on, and the goodbyes that Discord got.
async fn leave_after(session: Session, rejoins: bool, listed: bool, deleted: bool) -> Value {
    let bench = Bench::new().await;
    let mut seen = Value::Null;
    let result = bounded(async {
        if deleted {
            delete_member(&bench, "400000000000000000").await;
        }
        let first = now_millis_for_test() + 1;
        bench.world().here.insert(MEMBER, first);
        let (mut old, mut next) = (gateway(true).await, gateway(true).await);
        let runner = run(&bench, &old.mock.url, &next.mock.url).await;
        assert_eq!(old.mock.authentication().await["op"], 6);
        old.send(join(2, MEMBER, first)).await;
        assert_eq!(bench.settled(2).await, ("completed".into(), 1));
        let latest = if rejoins { first + A_MINUTE } else { first };
        let runner = (&old, runner);
        let runner = change_session(&bench, session, runner, &mut next, latest, listed).await;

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
async fn a_lost_session_ends_the_proof(session: Session, deleted: bool) {
    let stayed = leave_after(session, false, false, deleted).await;
    let rejoined = leave_after(session, true, false, deleted).await;
    assert_eq!(rejoined, stayed, "{session:?}");
    assert_eq!(rejoined["record"]["joined_at"], "first join");
    assert_eq!(rejoined["memory"], Value::Null, "{session:?}");
    assert_eq!(rejoined["goodbyes"], 0, "{session:?}");
}

#[tokio::test]
async fn onboarding_queue_resumed_session_keeps_the_proof() {
    for deleted in [false, true] {
        let seen = leave_after(Session::Resumed, false, false, deleted).await;
        assert_eq!(seen["memory"], Value::Null);
        assert_eq!(seen["goodbyes"], 1, "deleted: {deleted}");
    }
}

#[tokio::test]
async fn onboarding_queue_session_too_old_to_resume_ends_the_proof() {
    a_lost_session_ends_the_proof(Session::TooOld, true).await;
}

#[tokio::test]
async fn onboarding_queue_session_that_discord_refuses_ends_the_proof() {
    a_lost_session_ends_the_proof(Session::Refused, true).await;
}

#[tokio::test]
async fn onboarding_queue_lost_session_without_a_deletion_ends_the_proof_too() {
    for session in [Session::TooOld, Session::Refused] {
        a_lost_session_ends_the_proof(session, false).await;
    }
}

/// The member list of the next session says since when they are here. It does not
/// say that the bot saw them join, or that they never opted out since.
#[tokio::test]
async fn onboarding_queue_member_list_of_the_next_session_proves_no_stay() {
    let mut sent = vec![];
    for session in [Session::TooOld, Session::Refused] {
        for (rejoins, listed_since) in [(false, "first join"), (true, "latest join")] {
            for deleted in [false, true] {
                let seen = leave_after(session, rejoins, true, deleted).await;
                assert_eq!(seen["memory"], listed_since, "{session:?}");
                assert_eq!(seen["record"]["joined_at"], "first join", "{session:?}");
                if seen["goodbyes"] != 0 {
                    sent.push(format!("{session:?} {listed_since} deleted: {deleted}"));
                }
            }
        }
    }
    assert!(sent.is_empty(), "goodbyes without proof: {sent:#?}");
}

/// The bot saw the member join and missed that they left and came back. In the
/// next session they use the picker, accept the rules and leave. Then they join
/// once more, and the bot sees that stay. Returns the welcomes and goodbyes of the
/// stay that the bot did not see begin.
async fn sent_after_an_unseen_rejoin(
    session: Session,
    later: i64,
    listed: bool,
    deleted: bool,
) -> (usize, usize) {
    let bench = Bench::new().await;
    let mut unseen = (0, 0);
    let result = bounded(async {
        if deleted {
            delete_member(&bench, "400000000000000000").await;
        }
        let first = now_millis_for_test() + 1;
        bench.world().here.insert(MEMBER, first);
        let (mut old, mut ws) = (gateway(true).await, gateway(true).await);
        let runner = run(&bench, &old.mock.url, &ws.mock.url).await;
        assert_eq!(old.mock.authentication().await["op"], 6);
        let mut joined = join(2, MEMBER, first);
        joined["d"]["pending"] = true.into();
        old.send(joined).await;
        assert_eq!(bench.settled(2).await, ("completed".into(), 1));
        let latest = first + later;
        let runner = (&old, runner);
        let runner = change_session(&bench, session, runner, &mut ws, latest, listed).await;

        opens_the_picker(&bench).await;
        ws.send(rules(3, true, latest)).await;
        ws.send(rules(4, false, latest)).await;
        // The bot notices the accepted rules only of a member who was listed.
        saved(&bench, 4).await;
        if listed {
            assert_eq!(bench.settled(4).await, ("completed".into(), 1));
        }
        opens_the_picker(&bench).await;
        let goodbyes = leaves(&bench, &ws).await;
        let welcomes = bench.welcomed().len();
        unseen = (welcomes, goodbyes);

        joins(&bench, &ws).await;
        assert_eq!(leaves(&bench, &ws).await, goodbyes + 1, "one goodbye");
        assert_eq!(bench.welcomed().len(), welcomes + 1, "one welcome");
        runner.stop().await;
        next_start_sends_nothing_more(&bench).await;
        assert_eq!(bench.welcomed().len(), welcomes + 1);
    })
    .await;
    bench.finish(result).await;
    unseen
}

async fn unseen_rejoin_sends_nothing(session: Session) {
    let mut sent = vec![];
    for later in [WITHIN_A_SECOND, A_MINUTE] {
        for listed in [false, true] {
            for deleted in [false, true] {
                let case = sent_after_an_unseen_rejoin(session, later, listed, deleted).await;
                if case != (0, 0) {
                    sent.push(format!(
                        "{later} ms later, listed: {listed}, deleted: {deleted}, sent: {case:?}"
                    ));
                }
            }
        }
    }
    assert!(sent.is_empty(), "welcomes and goodbyes: {sent:#?}");
}

#[tokio::test]
async fn onboarding_queue_unseen_rejoin_before_an_expired_session_sends_nothing() {
    unseen_rejoin_sends_nothing(Session::TooOld).await;
}

#[tokio::test]
async fn onboarding_queue_unseen_rejoin_before_a_refused_session_sends_nothing() {
    unseen_rejoin_sends_nothing(Session::Refused).await;
}

/// What Discord says about the member when their queued welcome is due.
#[derive(Clone, Copy, Debug)]
enum Answer {
    SameJoin,
    WithinASecond,
    AMinuteLater,
    NoTime,
}

/// Discord refuses the welcome, and the bot stops. The next start works the queue
/// down. Returns how many more welcomes Discord gets.
async fn welcomes_from_the_queue(session: Session, answer: Answer, deleted: bool) -> usize {
    let bench = Bench::new().await;
    let mut sent = 0;
    let result = bounded(async {
        if deleted {
            delete_member(&bench, "400000000000000000").await;
        }
        let first = now_millis_for_test() + 1;
        bench.world().here.insert(MEMBER, first);
        bench.world().refuse_posts = true;
        let (ws, runner) = bench.start().await;
        ws.send(join(2, MEMBER, first)).await;
        let reason = failure(runner).await;
        assert!(
            reason.contains("onboarding worker failed (discord)"),
            "{reason}"
        );
        drop(ws);
        let refused = bench.welcomed().len();
        assert_eq!(refused, 1);

        let here_since = match answer {
            Answer::SameJoin | Answer::NoTime => first,
            Answer::WithinASecond => first + WITHIN_A_SECOND,
            Answer::AMinuteLater => first + A_MINUTE,
        };
        {
            let mut world = bench.world();
            world.refuse_posts = false;
            world.hide_join_times = matches!(answer, Answer::NoTime);
            world.here.insert(MEMBER, here_since);
        }
        if session == Session::TooOld {
            wait_too_long(&bench).await;
        }
        let (mut saved_session, mut next) = (gateway(true).await, gateway(true).await);
        let runner = run(&bench, &saved_session.mock.url, &next.mock.url).await;
        if session == Session::TooOld {
            assert_eq!(next.mock.authentication().await["op"], 2);
        } else {
            assert_eq!(saved_session.mock.authentication().await["op"], 6);
        }
        if session == Session::Refused {
            saved_session.send(json!({"op":9,"d":false})).await;
            assert_eq!(next.mock.authentication().await["op"], 2);
        }
        if session == Session::Resumed {
            saved_session.send(resumed(3)).await;
        } else {
            begin_the_next_session(&bench, &next, None).await;
        }
        assert_eq!(bench.settled(2).await, ("completed".into(), 2));
        sent = bench.welcomed().len() - refused;
        assert_eq!(bench.recorded(EVENT_ONBOARDING_PROMPTED).await.len(), sent);
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
    sent
}

/// The queue still does its work after a lost session. Discord's own join time
/// says that the member is in the stay that the bot saw begin.
#[tokio::test]
async fn onboarding_queue_queued_welcome_survives_a_lost_session() {
    for session in [Session::Resumed, Session::TooOld, Session::Refused] {
        for deleted in [false, true] {
            let sent = welcomes_from_the_queue(session, Answer::SameJoin, deleted).await;
            assert_eq!(sent, 1, "{session:?} deleted: {deleted}");
        }
    }
}

/// Before Discord replays what the bot missed, nothing says that it missed a leave
/// and a rejoin. So only the same join time counts, also in a resumed session.
#[tokio::test]
async fn onboarding_queue_queued_welcome_in_a_resumed_session_needs_the_same_join_time() {
    let mut sent = vec![];
    for answer in [Answer::WithinASecond, Answer::AMinuteLater, Answer::NoTime] {
        for deleted in [false, true] {
            if welcomes_from_the_queue(Session::Resumed, answer, deleted).await > 0 {
                sent.push(format!("{answer:?} deleted: {deleted}"));
            }
        }
    }
    assert!(sent.is_empty(), "welcomes without proof: {sent:#?}");
}

/// The member left and came back within a second, and the bot has yet to hear of
/// it. The queue works on their first welcome meanwhile.
#[tokio::test]
async fn onboarding_queue_replayed_rejoin_brings_the_only_welcome() {
    let bench = Bench::new().await;
    let result = bounded(async {
        let first = now_millis_for_test() + 1;
        bench.world().here.insert(MEMBER, first);
        bench.world().refuse_posts = true;
        let (ws, runner) = bench.start().await;
        ws.send(join(2, MEMBER, first)).await;
        failure(runner).await;
        drop(ws);
        let refused = bench.welcomed().len();
        bench.world().refuse_posts = false;

        let latest = first + WITHIN_A_SECOND;
        bench.world().here.insert(MEMBER, latest);
        let (ws, runner) = bench.start().await;
        // The first event of the replay opens the queue. It is about someone else.
        ws.send(left(3, MEMBER + 1)).await;
        for (seq, attempts) in [(2, 2), (3, 1)] {
            assert_eq!(bench.settled(seq).await, ("completed".into(), attempts));
        }
        let early = bench.welcomed().len() - refused;
        ws.send(left(4, MEMBER)).await;
        ws.send(join(5, MEMBER, latest)).await;
        for seq in 4..=5 {
            assert_eq!(bench.settled(seq).await, ("completed".into(), 1));
        }
        let sent = (early, bench.welcomed().len() - refused, bench.goodbyes());
        assert_eq!(sent, (0, 1, 0), "early, all welcomes, goodbyes");
        assert_eq!(leaves(&bench, &ws).await, 1);
        runner.stop().await;
        next_start_sends_nothing_more(&bench).await;
        assert_eq!(bench.welcomed().len(), refused + 1);
    })
    .await;
    bench.finish(result).await;
}

/// Which try of the queue meets the end of the session.
#[derive(Clone, Copy, Debug)]
enum Try {
    First,
    /// The send lane was busy, and the same process tries again.
    AfterABusyLane,
    /// Discord refused the message, and the next process tries again.
    AfterARestart,
}

/// Discord ends the session, and the queue works on a welcome before the bot could
/// save that. The member may be in another stay by then. Returns the welcomes and
/// goodbyes about the stay that the bot did not see begin, or did not see last.
async fn sent_before_the_end_is_saved(
    attempt: Try,
    answer: Answer,
    listed: bool,
) -> (usize, usize) {
    let bench = Bench::new().await;
    let mut sent = (0, 0);
    let result = bounded(async {
        let first = now_millis_for_test() + 1;
        bench.world().here.insert(MEMBER, first);
        if matches!(attempt, Try::AfterARestart) {
            bench.world().refuse_posts = true;
            let (ws, runner) = bench.start().await;
            ws.send(join(2, MEMBER, first)).await;
            failure(runner).await;
            drop(ws);
            bench.world().refuse_posts = false;
        }
        let refused = bench.welcomed().len();
        let (busy, pause_at) = match attempt {
            Try::AfterABusyLane => (WELCOME_REQUESTS - 1..WELCOME_REQUESTS, WELCOME_REQUESTS - 1),
            // Right before Discord says who the member is.
            Try::First | Try::AfterARestart => (0..0, WELCOME_REQUESTS - 2),
        };
        let (runtime, lane) = lane_with(&bench, busy, pause_at);
        let (mut old, mut next) = (gateway(true).await, gateway(true).await);
        let runner = run_with(
            &bench,
            runtime,
            None,
            &old.mock.url,
            &next.mock.url,
            |_, _| {},
        )
        .await;
        assert_eq!(old.mock.authentication().await["op"], 6);
        if matches!(attempt, Try::AfterARestart) {
            old.send(resumed(3)).await;
            saved(&bench, 3).await;
        } else {
            old.send(join(2, MEMBER, first)).await;
        }
        lane.reached.notified().await;

        // The bot can read its saved session, and cannot change it.
        let mut unsaved = bench.db.pool().begin().await.unwrap();
        sqlx::query("SELECT FROM gateway_sessions FOR UPDATE")
            .execute(&mut *unsaved)
            .await
            .unwrap();
        let here_since = match answer {
            Answer::SameJoin | Answer::NoTime => first,
            Answer::WithinASecond => first + WITHIN_A_SECOND,
            Answer::AMinuteLater => first + A_MINUTE,
        };
        {
            let mut world = bench.world();
            world.hide_join_times = matches!(answer, Answer::NoTime);
            world.here.insert(MEMBER, here_since);
        }
        old.send(json!({"op":9,"d":false})).await;
        assert_eq!(next.mock.authentication().await["op"], 2);
        describe_the_next_session(&next, listed.then_some(here_since)).await;
        lane.resume.notify_one();
        bench.settled(2).await;
        let saved_session = bench.store().load().await.unwrap().unwrap().session_id;
        assert_eq!(saved_session, SESSION, "the end is not saved yet");
        unsaved.rollback().await.unwrap();
        in_the_next_session(&bench).await;

        opens_the_picker(&bench).await;
        let goodbyes = leaves(&bench, &next).await;
        let welcomes = bench.welcomed().len();
        sent = (welcomes - refused, goodbyes);

        bench.world().hide_join_times = false;
        joins(&bench, &next).await;
        assert_eq!(leaves(&bench, &next).await, goodbyes + 1, "one goodbye");
        assert_eq!(bench.welcomed().len(), welcomes + 1, "one welcome");
        runner.stop().await;
        next_start_sends_nothing_more(&bench).await;
        assert_eq!(bench.welcomed().len(), welcomes + 1);
    })
    .await;
    bench.finish(result).await;
    sent
}

async fn nothing_is_sent_before_the_end_is_saved(attempt: Try) {
    let mut sent = vec![];
    for answer in [Answer::WithinASecond, Answer::AMinuteLater, Answer::NoTime] {
        for listed in [false, true] {
            let case = sent_before_the_end_is_saved(attempt, answer, listed).await;
            if case != (0, 0) {
                sent.push(format!("{answer:?}, listed: {listed}, sent: {case:?}"));
            }
        }
    }
    assert!(sent.is_empty(), "welcomes and goodbyes: {sent:#?}");
}

#[tokio::test]
async fn onboarding_queue_unsaved_end_of_a_session_brings_no_welcome() {
    nothing_is_sent_before_the_end_is_saved(Try::First).await;
}

#[tokio::test]
async fn onboarding_queue_unsaved_end_of_a_session_brings_no_welcome_after_a_busy_lane() {
    nothing_is_sent_before_the_end_is_saved(Try::AfterABusyLane).await;
}

#[tokio::test]
async fn onboarding_queue_unsaved_end_of_a_session_brings_no_welcome_after_a_restart() {
    nothing_is_sent_before_the_end_is_saved(Try::AfterARestart).await;
}

/// Discord says that the member is in the stay that the bot saw begin.
#[tokio::test]
async fn onboarding_queue_unsaved_end_of_a_session_keeps_the_welcome_of_the_same_stay() {
    for attempt in [Try::First, Try::AfterABusyLane, Try::AfterARestart] {
        let sent = sent_before_the_end_is_saved(attempt, Answer::SameJoin, true).await;
        assert_eq!(sent, (1, 0), "{attempt:?}");
    }
}

#[tokio::test]
async fn onboarding_queue_queued_welcome_after_a_lost_session_needs_the_same_join_time() {
    let mut sent = vec![];
    for session in [Session::TooOld, Session::Refused] {
        for answer in [Answer::WithinASecond, Answer::AMinuteLater, Answer::NoTime] {
            for deleted in [false, true] {
                if welcomes_from_the_queue(session, answer, deleted).await > 0 {
                    sent.push(format!("{session:?} {answer:?} deleted: {deleted}"));
                }
            }
        }
    }
    assert!(sent.is_empty(), "welcomes without proof: {sent:#?}");
}

/// The first restart loses the session. The second one resumes the next
/// session, and that does not bring the proof back. A new join does.
#[tokio::test]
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

/// Discord refuses the goodbye, and the bot stops. The bot may also have
/// restarted during the stay. Returns how many more goodbyes Discord gets.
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
async fn onboarding_queue_queued_goodbye_keeps_its_proof_when_the_session_is_lost() {
    let sent = goodbyes_from_the_queue(true, Meanwhile::TheSessionIsLost).await;
    assert_eq!(sent, 1);
}

#[tokio::test]
async fn onboarding_queue_queued_goodbye_is_not_sent_after_an_opt_out_or_a_deletion() {
    for meanwhile in [Meanwhile::OptedOutAndBackIn, Meanwhile::DeletedAgain] {
        let sent = goodbyes_from_the_queue(false, meanwhile).await;
        assert_eq!(sent, 0, "{meanwhile:?}");
    }
}

#[tokio::test]
async fn onboarding_queue_opt_out_or_deletion_ends_the_proof_that_a_restart_kept() {
    for meanwhile in [Meanwhile::OptedOutAndBackIn, Meanwhile::DeletedAgain] {
        let sent = goodbyes_from_the_queue(true, meanwhile).await;
        assert_eq!(sent, 0, "{meanwhile:?}");
    }
}
