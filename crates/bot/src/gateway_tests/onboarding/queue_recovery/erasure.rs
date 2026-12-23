//! An operator erases a member. Discord may still hold events about them from
//! before that, and nothing on record tells those from new ones. So the bot must
//! not get them any more.

use two_bot_core::funnel::now_millis_for_test;
use two_bot_core::onboarding::START_BUTTON_ID;
use two_bot_cutover::db::{record_event, FunnelWrite};

use super::lost_session::{start_after, wait_too_long};
use super::restart::{delete_member, joins, leaves, next_start_sends_nothing_more, saved};
use super::*;

/// What happened while the bot was away, before the erasure.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Missed {
    Join,
    JoinAndLeave,
    Leave,
    LeaveAndRejoin,
}

impl Missed {
    fn events(self) -> Vec<Value> {
        match self {
            Self::Join => vec![join(3, MEMBER, JOINED_AT)],
            Self::JoinAndLeave => vec![join(3, MEMBER, JOINED_AT), left(4, MEMBER)],
            Self::Leave => vec![left(3, MEMBER)],
            Self::LeaveAndRejoin => vec![left(3, MEMBER), join(4, MEMBER, REJOINED_AT)],
        }
    }

    /// When the stay began in which the member is now.
    fn here_since(self) -> Option<i64> {
        match self {
            Self::Join => Some(JOINED_AT),
            Self::LeaveAndRejoin => Some(REJOINED_AT),
            Self::JoinAndLeave | Self::Leave => None,
        }
    }
}

async fn nothing_is_known_or_sent(bench: &Bench, when: &str) {
    assert_eq!((bench.welcomed(), bench.goodbyes()), (vec![], 0), "{when}");
    let rows: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM members WHERE member_id = $1)
              + (SELECT count(*) FROM events WHERE member_id = $1)
              + (SELECT count(*) FROM gateway_onboarding_jobs WHERE strpos(payload, $1) > 0)",
    )
    .bind(MEMBER.to_string())
    .fetch_one(bench.db.pool())
    .await
    .unwrap();
    assert_eq!(rows, 0, "{when}: a record or a marker came back");
}

/// The bot comes back after the erasure and restarts once more. Then the member
/// begins a new stay, and the bot sees it.
async fn late_events_send_nothing(missed: Missed) {
    let bench = Bench::new().await;
    let result = bounded_by(Duration::from_secs(60), async {
        let known = match missed {
            Missed::Leave | Missed::LeaveAndRejoin => {
                vec![fact(EventType::MemberJoin, MEMBER, JOINED_AT)]
            }
            Missed::Join | Missed::JoinAndLeave => vec![],
        };
        bench.store_dispatch(2, known, None).await;
        if let Some(since) = missed.here_since() {
            bench.world().here.insert(MEMBER, since);
        }
        bench.erase(MEMBER).await;

        let (_ws, runner) = start_after(&bench, &missed.events()).await;
        nothing_is_known_or_sent(&bench, "after the erasure").await;
        runner.stop().await;
        let (ws, runner) = start_after(&bench, &[]).await;
        nothing_is_known_or_sent(&bench, "after one more restart").await;

        if missed.here_since().is_some() {
            leaves(&bench, &ws).await;
        }
        let goodbyes = bench.goodbyes();
        joins(&bench, &ws).await;
        assert_eq!(bench.welcomed(), [MEMBER], "a new stay is a normal one");
        assert_eq!(bench.recorded(EVENT_ONBOARDING_PROMPTED).await, [MEMBER]);
        assert_eq!(leaves(&bench, &ws).await, goodbyes + 1);
        runner.stop().await;
        next_start_sends_nothing_more(&bench).await;
        assert_eq!(bench.welcomed(), [MEMBER]);
    })
    .await;
    bench.finish(result).await;
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_join_from_before_an_operator_erasure_sends_nothing() {
    late_events_send_nothing(Missed::Join).await;
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_join_and_leave_from_before_an_operator_erasure_send_nothing() {
    late_events_send_nothing(Missed::JoinAndLeave).await;
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_leave_from_before_an_operator_erasure_sends_nothing() {
    late_events_send_nothing(Missed::Leave).await;
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_rejoin_from_before_an_operator_erasure_sends_nothing() {
    late_events_send_nothing(Missed::LeaveAndRejoin).await;
}

/// The operator should pause the bot first. If the bot runs on, it may already
/// have the join.
#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_operator_erasure_ends_the_session_of_a_running_bot() {
    let bench = Bench::new().await;
    let result = bounded(async {
        let (ws, runner) = bench.start().await;
        ws.send(resumed(2)).await;
        saved(&bench, 2).await;
        bench.world().here.insert(MEMBER, JOINED_AT);
        bench.erase(MEMBER).await;
        let late = join(3, MEMBER, JOINED_AT);
        ws.send(late.clone()).await;
        while !runner.task.is_finished() && bench.recorded("member_join").await.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        nothing_is_known_or_sent(&bench, "while the bot ran").await;
        let reason = failure(runner).await;
        assert!(reason.contains("saved gateway session is gone"), "{reason}");
        drop(ws);
        assert!(bench.store().load().await.unwrap().is_none());

        let (ws, runner) = start_after(&bench, &[late]).await;
        nothing_is_known_or_sent(&bench, "after the restart").await;
        let (other, now) = (MEMBER + 1, now_millis_for_test());
        bench.world().here.insert(other, now);
        let seq = bench.sequence().await + 1;
        ws.send(join(seq, other, now)).await;
        assert_eq!(bench.settled(seq).await, ("completed".into(), 1));
        assert_eq!(bench.welcomed(), [other], "everybody else joins as before");
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

/// The completed request says which stay is older. The operator's erasure takes
/// the request, and nothing says it any more.
#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_operator_erasure_after_a_completed_request_sends_nothing() {
    let bench = Bench::new().await;
    let result = bounded(async {
        delete_member(&bench, "400000000000000000").await;
        bench.erase(MEMBER).await;
        let requests: i64 = sqlx::query_scalar("SELECT count(*) FROM retention_deletion_requests")
            .fetch_one(bench.db.pool())
            .await
            .unwrap();
        assert_eq!(requests, 0);
        bench.world().here.insert(MEMBER, JOINED_AT);
        let (_ws, runner) = start_after(&bench, &[join(2, MEMBER, JOINED_AT)]).await;
        nothing_is_known_or_sent(&bench, "after both").await;
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

/// Without an operator erasure a completed request can only go with its server's
/// data. What it stopped does not wake up, and the next stay is a normal one.
#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_expired_request_does_not_wake_what_it_stopped() {
    let bench = Bench::new().await;
    let result = bounded(async {
        delete_member(&bench, "400000000000000000").await;
        bench.world().here.insert(MEMBER, JOINED_AT);
        let (_ws, runner) = start_after(&bench, &[join(2, MEMBER, JOINED_AT)]).await;
        assert_eq!(bench.settled(2).await, ("completed".into(), 1));
        assert!(bench.welcomed().is_empty());
        runner.stop().await;

        sqlx::query("DELETE FROM retention_deletion_requests")
            .execute(bench.db.pool())
            .await
            .unwrap();
        let (ws, runner) = start_after(&bench, &[]).await;
        assert!(bench.welcomed().is_empty());
        assert!(bench.recorded(EVENT_ONBOARDING_PROMPTED).await.is_empty());
        leaves(&bench, &ws).await;
        joins(&bench, &ws).await;
        assert_eq!(bench.welcomed(), [MEMBER]);
        assert_eq!(bench.recorded(EVENT_ONBOARDING_PROMPTED).await, [MEMBER]);
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

/// The bot cannot read when the request was completed. It keeps the job until it
/// can, and sends nothing before.
#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_unreadable_request_sends_nothing_and_keeps_the_job() {
    let bench = Bench::new().await;
    let result = bounded(async {
        delete_member(&bench, "400000000000000000").await;
        bench.store_join(2, MEMBER, JOINED_AT, RECEIPT_AT).await;
        bench.world().here.insert(MEMBER, JOINED_AT);
        sqlx::query("ALTER TABLE retention_deletion_requests RENAME TO unreadable")
            .execute(bench.db.pool())
            .await
            .unwrap();
        let (ws, runner) = bench.start().await;
        ws.send(resumed(3)).await;
        let reason = failure(runner).await;
        assert!(
            reason.contains("onboarding worker failed (store)"),
            "{reason}"
        );
        assert!(posts(&bench.mock).is_empty());
        assert_eq!(bench.open_jobs().await, 1);

        sqlx::query("ALTER TABLE unreadable RENAME TO retention_deletion_requests")
            .execute(bench.db.pool())
            .await
            .unwrap();
        let (_ws, runner) = start_after(&bench, &[]).await;
        assert_eq!(bench.settled(2).await, ("completed".into(), 2));
        assert!(posts(&bench.mock).is_empty());
        assert!(bench.recorded(EVENT_ONBOARDING_PROMPTED).await.is_empty());
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

/// The member accepts the rules, or `pending` says that they still have to.
pub(super) fn rules(seq: u64, pending: bool, joined_at: i64) -> Value {
    json!({"op":0,"s":seq,"t":"GUILD_MEMBER_UPDATE","d":{
        "guild_id":server().to_string(),
        "user":{"id":MEMBER.to_string(),"username":"mock-member","discriminator":"0","bot":false},
        "roles":[],"pending":pending,"joined_at":joined_at_wire(joined_at)
    }})
}

/// The member stays, and nothing tells their stay from one before the erasure or
/// the opt-out. They can use the picker, but neither that nor the accepted rules
/// bring a message about them. A new join does.
async fn only_a_new_join_brings_messages(bench: &Bench, ws: &GatewayFixture) {
    opens_the_picker(bench).await;
    let seq = bench.sequence().await;
    ws.send(rules(seq + 1, true, JOINED_AT)).await;
    ws.send(rules(seq + 2, false, JOINED_AT)).await;
    assert_eq!(bench.settled(seq + 2).await, ("completed".into(), 1));
    let prompted = bench.recorded(EVENT_ONBOARDING_PROMPTED).await;
    opens_the_picker(bench).await;
    leaves(bench, ws).await;
    let sent = (bench.welcomed(), bench.goodbyes());
    assert_eq!(sent, (vec![], 0), "in the same stay");
    assert!(prompted.is_empty());

    joins(bench, ws).await;
    assert_eq!(bench.welcomed(), [MEMBER], "a new stay is a normal one");
    assert_eq!(bench.recorded(EVENT_ONBOARDING_PROMPTED).await, [MEMBER]);
    assert_eq!(leaves(bench, ws).await, 1);
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_same_stay_after_an_opt_in_sends_nothing() {
    let bench = Bench::new().await;
    let result = bounded(async {
        bench.world().here.insert(MEMBER, JOINED_AT);
        let (ws, runner) = bench.start().await;
        let mut waiting = join(2, MEMBER, JOINED_AT);
        waiting["d"]["pending"] = true.into();
        ws.send(waiting).await;
        assert_eq!(bench.settled(2).await, ("completed".into(), 1));
        bench.opt_out_and_back_in(MEMBER).await;
        only_a_new_join_brings_messages(&bench, &ws).await;
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

/// The member was here all the time. If `imported`, the operator then loads the
/// member list, which gives them a join time again.
async fn same_stay_after_an_operator_erasure(imported: bool) {
    let bench = Bench::new().await;
    let result = bounded(async {
        let known = vec![fact(EventType::MemberJoin, MEMBER, JOINED_AT)];
        bench.store_dispatch(2, known, None).await;
        bench.world().here.insert(MEMBER, JOINED_AT);
        bench.erase(MEMBER).await;
        if imported {
            let listed = FunnelWrite {
                member_id: Some(MEMBER.to_string()),
                guild_id: server().to_string(),
                event_type: "member_join".into(),
                occurred_at: joined_at_wire(JOINED_AT),
                source: "backfill:member_list".into(),
                metadata: None,
            };
            let db = CutoverDb::from_pool(bench.db.pool().clone());
            assert!(record_event(&db, &listed).await.unwrap().0);
        }
        // The bot notices the accepted rules only if this start describes the server.
        wait_too_long(&bench).await;
        let (ws, runner) = start_after(&bench, &[]).await;
        only_a_new_join_brings_messages(&bench, &ws).await;
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_same_stay_after_an_operator_erasure_sends_nothing() {
    same_stay_after_an_operator_erasure(false).await;
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_imported_member_list_is_no_new_join() {
    same_stay_after_an_operator_erasure(true).await;
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_opted_out_member_is_not_named_when_they_leave() {
    let bench = Bench::new().await;
    let result = bounded(async {
        let (ws, runner) = bench.start().await;
        joins(&bench, &ws).await;
        let db = CutoverDb::from_pool(bench.db.pool().clone());
        let (guild, member) = (server().to_string(), MEMBER.to_string());
        opt_out_member(&db, &guild, &member, "queue-recovery-test")
            .await
            .unwrap();
        assert_eq!(leaves(&bench, &ws).await, 0);
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

/// `/reopen`, or the button in the start channel.
fn picker_request(from_start: bool) -> OnboardingJob {
    let server = server().to_string();
    let mut request = json!({
        "application_id":"999","authorizing_integration_owners":{"0":server},
        "id":"333","token":"mock-callback","version":1,"guild_id":server,
        "attachment_size_limit":10485760,
        "member":{"user":{"id":MEMBER.to_string(),"username":"mock-member","discriminator":"0"},
            "permissions":"0","roles":[],"deaf":false,"mute":false,"flags":0},
        "type":2,
        "data":{"id":"444","name":"reopen","type":1,
            "options":[{"name":"kind","type":3,"value":"session"}]}
    });
    if from_start {
        request["type"] = 3.into();
        request["data"] = json!({"custom_id":START_BUTTON_ID,"component_type":2,"values":[]});
        request["message"] = json!({
            "id":"98","channel_id":"12","type":0,"content":"","tts":false,"pinned":false,"flags":0,
            "author":{"id":"999","username":"bot","discriminator":"0","bot":true},
            "timestamp":"2026-12-04T00:00:00.000000+00:00","edited_timestamp":null,
            "mention_everyone":false,"mentions":[],"mention_roles":[],"attachments":[],"embeds":[]
        });
    }
    OnboardingJob::Interaction(Box::new(serde_json::from_value(request).unwrap()))
}

/// The start channel exists only in production and in staging.
pub(super) async fn opens_the_picker(bench: &Bench) {
    let executor = ActionExecutor::with_proxy(TOKEN.into(), Some(bench.mock.origin())).unwrap();
    let runtime = bench.runtime(executor);
    let replies = || {
        let requests = bench.mock.requests();
        let edits = requests.iter().filter(|request| request.method == "PATCH");
        edits
            .map(|edit| serde_json::from_slice::<Value>(&edit.body).unwrap())
            .collect::<Vec<_>>()
    };
    let has_start = std::env::var_os("TWO_DEPLOY_ENV").is_some();
    for (from_start, answers) in [(false, 1), (true, usize::from(has_start))] {
        let before = replies().len();
        runtime
            .handle(picker_request(from_start), now_millis_for_test())
            .await
            .unwrap();
        let replies = replies();
        assert_eq!(
            replies.len(),
            before + answers,
            "from the start channel: {from_start}"
        );
        let reply = replies.last().unwrap();
        let text = reply["content"].as_str().unwrap();
        assert!(text.contains("Here's your session picker"), "{text}");
        assert_ne!(reply["components"], json!([]));
    }
}

/// The bot missed the join and says nothing. The member can still open the picker
/// themselves.
#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_erased_member_can_still_open_the_picker() {
    let bench = Bench::new().await;
    let result = bounded(async {
        bench.world().here.insert(MEMBER, JOINED_AT);
        bench.erase(MEMBER).await;
        let (_ws, runner) = start_after(&bench, &[join(2, MEMBER, JOINED_AT)]).await;
        nothing_is_known_or_sent(&bench, "before they ask").await;
        opens_the_picker(&bench).await;
        nothing_is_known_or_sent(&bench, "after they asked").await;
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}
