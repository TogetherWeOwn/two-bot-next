//! Acceptance tests: the guild voice actor makes dispatch and maintenance
//! progress under continuous inbox traffic.
//!
//! Historically the actor loop used a biased `select!` with `inbox.recv()`
//! first, ahead of dispatch, timer and maintenance, so sustained churn could
//! starve ready work even while command receipt updated the progress stamp.
//!
//! `ActorScheduler` now rotates through the four branches (Inbox, Dispatch,
//! Maintenance, Timer) in a fair ring with a bounded pre-timer inbox drain
//! (capped by both `VOICE_ACTOR_MAX_CONSECUTIVE_INBOX_TURNS` and `tick_every`):
//!
//! - Bound consecutive inbox-drain turns with a deterministic fair scheduling
//!   policy so already-ready dispatch and due timer/maintenance each get a
//!   turn under continuously ready inbox traffic. Do not rely on random
//!   `select!` fairness as the only oracle: these tests use FIFO Status and
//!   creator probes as deterministic turn counters, never timing races.
//! - The turn bound lives in one source of truth: a single constant in
//!   `voice_rooms.rs` (`VOICE_ACTOR_MAX_CONSECUTIVE_INBOX_TURNS`, value 1..=32).
//!   The exhaustive state-space test pins worst-case waits across all
//!   reachable states: at most 3 inbox, 66 dispatch, 66 maintenance, and
//!   99 timer turns.
//! - Preserve command arrival order (FIFO), current-live-state and stale-ticket
//!   fencing, and the no-maintenance-between-create-and-priority-move
//!   invariant. Stop/shutdown stays responsive; no in-flight Discord mutation
//!   is dropped or cancelled to force fairness. Dispatch turns still run to
//!   completion (observe-and-recover, never future-dropping).
//! - Expose a compact agent-facing diagnosis without high-cardinality labels
//!   or raw member data: a gauge
//!   `two_bot_voice_actor_inbox_turn_bound` reporting the bound, plus counters
//!   `two_bot_voice_actor_inbox_turns_total` (every processed inbox command)
//!   and `two_bot_voice_actor_dispatch_turns_total` (every dispatch turn that
//!   ran). The metrics test pins these exact series names.
//! - No new public command and no flood-sensitive per-turn log spam. Benign
//!   churn stays silent; humans keep timely room moves and ordinary failure
//!   replies.
//!
//! Oracle design: the inbox is an FIFO unbounded channel, so a Status or
//! creator probe sent after N churn commands replies only after those N
//! commands were processed. The probe reply content itself (tracked rooms,
//! creator ids) proves whether dispatch or maintenance interleaved before the
//! probe, with no timing race. Tests that must read shared REST/store state at
//! probe time hang the inbox for one bounded revalidate timeout behind the
//! probe, so the actor cannot advance past the probe before the check.
//!
//! The `control_` tests use only today's seams and pass on the baseline; the
//! remaining `fair_` and `scheduling_` tests are the failing-first matrix.
//!
//! Skills used: test-driven-development.

use super::*;
use std::sync::Arc;
use std::time::Duration;

/// Flood member ids start here so they never collide with the fixed `MEMBER`
/// (300), `CREATOR` (200) or probe targets used below.
const CHURN_BASE: u64 = 10_000;

/// Send `count` benign Display churn commands starting at `base`.
fn send_churn(tx: &mpsc::UnboundedSender<ActorCommand>, base: u64, count: usize) {
    for offset in 0..count {
        let member = base + offset as u64;
        tx.send(ActorCommand::Display {
            member_id: member,
            display: format!("churn {member}"),
        })
        .expect("inbox must accept churn");
    }
}

/// A Join ticket for `member` into `CREATOR` on the worker's live view.
fn creator_ticket(worker: &GuildRoomWorker<Store, Http>, member: u64) -> JoinTicket {
    worker
        .live
        .voice_update(member, Some(CREATOR), Some(false))
        .expect("ticket for a joined creator channel")
}

/// Send one accepted Join for `member` with `display` through the inbox.
fn send_join(
    tx: &mpsc::UnboundedSender<ActorCommand>,
    ticket: JoinTicket,
    display: &str,
    seed: u64,
) {
    tx.send(ActorCommand::Join {
        ticket,
        display: display.to_owned(),
        seed,
        created_at: NOW.to_owned(),
        received: tokio::time::Instant::now(),
    })
    .expect("inbox must accept the join");
}

/// Await a Status probe with a generous bound so a wedged actor fails fast
/// instead of hanging the suite.
async fn await_status(rx: oneshot::Receiver<WorkerStatus>, label: &str) -> WorkerStatus {
    tokio::time::timeout(Duration::from_secs(10), rx)
        .await
        .unwrap_or_else(|_| panic!("{label} must reply within 10 s"))
        .expect("status oneshot must deliver")
}

/// Spawn the actor loop on `worker` with the standard 100 ms tick. The first
/// timer tick is immediately ready, so timer/maintenance tests need no clock
/// advance on live time.
fn spawn_actor(
    worker: GuildRoomWorker<Store, Http>,
    rx: mpsc::UnboundedReceiver<ActorCommand>,
) -> tokio::task::JoinHandle<GuildRoomWorker<Store, Http>> {
    tokio::spawn(async move {
        let mut worker = worker;
        let backpressure = ActorInboxBackpressure::default();
        run_actor_with_limits(
            &mut worker,
            rx,
            Duration::from_millis(100),
            ActorLimits::default(),
            &backpressure,
        )
        .await;
        worker
    })
}

#[tokio::test]
async fn control_stale_ticket_fenced_under_churn() {
    let (live, store, http, trace) = fixture();
    let worker = GuildRoomWorker::load(live, store, http).await.unwrap();
    let ticket = creator_ticket(&worker, MEMBER);
    worker.live.voice_update(MEMBER, None, Some(false));
    let (tx, rx) = mpsc::unbounded_channel();
    send_churn(&tx, CHURN_BASE, 50);
    send_join(&tx, ticket, "new room", 7);
    let (s1_tx, s1_rx) = oneshot::channel();
    tx.send(ActorCommand::Status(s1_tx)).unwrap();

    let handle = spawn_actor(worker, rx);
    let status = await_status(s1_rx, "S1").await;
    assert_eq!(
        status.tracked_rooms, 0,
        "a stale ticket must not create a room"
    );
    drop(tx);
    tokio::time::timeout(Duration::from_secs(10), handle)
        .await
        .expect("actor must exit after inbox close")
        .unwrap();
    assert!(
        !trace.lock().unwrap().iter().any(|call| call == "create"),
        "no Discord create for a stale ticket: {:?}",
        trace.lock().unwrap()
    );
}

#[tokio::test]
async fn control_in_flight_dispatch_not_dropped_for_fairness() {
    let (live, store, mut http, trace) = owned_room();
    let gate = Arc::new(LimitGate::default());
    http.limit_gate = Some(Arc::clone(&gate));
    let mut worker = GuildRoomWorker::load(live, store, http).await.unwrap();
    let super::limit::LimitReply::Queued { .. } =
        worker.apply_limit(MEMBER, false, LimitCommand::Limit(LimitArg::Value(3)))
    else {
        panic!("the limit must queue");
    };
    worker.queue.enqueue(
        GUILD,
        RoomAction::RenameRoom {
            channel_id: 500,
            name: "den".to_owned(),
        },
    );
    let (tx, rx) = mpsc::unbounded_channel();
    let handle = spawn_actor(worker, rx);
    tokio::time::timeout(Duration::from_secs(5), gate.sent.notified())
        .await
        .expect("the limit write must go live");
    send_churn(&tx, CHURN_BASE, 200);
    gate.release.notify_one();
    let mut done = false;
    for _ in 0..200 {
        if trace
            .lock()
            .unwrap()
            .iter()
            .any(|entry| entry == "limit:500:3")
        {
            done = true;
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(done, "the held write must land after release");
    drop(tx);
    tokio::time::timeout(Duration::from_secs(10), handle)
        .await
        .expect("actor must exit after inbox close")
        .unwrap();
}

/// Every command of a burst after the 32nd used to wait for a timer tick.
#[tokio::test(start_paused = true)]
async fn a_burst_with_nothing_else_to_do_needs_no_timer_tick() {
    let (live, store, http, _) = fixture();
    let mut worker = GuildRoomWorker::load(live, store, http).await.unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    send_churn(&tx, CHURN_BASE, 250);
    let (status_tx, status_rx) = oneshot::channel();
    tx.send(ActorCommand::Status(status_tx)).unwrap();
    let tick = Duration::from_secs(5);
    let started = tokio::time::Instant::now();
    let backpressure = ActorInboxBackpressure::default();
    tokio::select! {
        () = run_actor_with_limits(&mut worker, rx, tick, ActorLimits::default(), &backpressure) => {
            panic!("the actor stopped");
        }
        status = status_rx => drop(status.expect("status reply")),
    }
    assert!(
        started.elapsed() < tick,
        "250 queued commands took {:?}",
        started.elapsed()
    );
}

#[tokio::test(start_paused = true)]
async fn attendance_repair_runs_on_time_during_slow_db_flood() {
    let (live, store, http, _) = fixture();
    store.ev_bindings.lock().unwrap().push(EventVoiceBinding {
        channel: EVENT_ROOM,
        event_id: "event".to_owned(),
        instance: OffsetDateTime::UNIX_EPOCH,
    });
    let attendance = Arc::clone(&store.attendance);
    {
        let mut att = attendance.lock().unwrap();
        att.write_delay = Some(Duration::from_millis(10));
        att.write_errors.push_back(StoreError::Unavailable);
    }
    let mut worker = GuildRoomWorker::load(live.clone(), store, http)
        .await
        .unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    tx.send(ActorCommand::EventVoicePresence {
        member_id: MEMBER,
        previous: None,
        current: Some(EVENT_ROOM),
    })
    .unwrap();
    for offset in 0..13_500u64 {
        tx.send(ActorCommand::EventVoicePresence {
            member_id: CHURN_BASE + offset,
            previous: None,
            current: Some(900),
        })
        .unwrap();
    }
    let started = tokio::time::Instant::now();
    let handle = tokio::spawn(async move {
        run_actor(&mut worker, rx, Duration::from_millis(250)).await;
    });
    tokio::time::sleep(Duration::from_millis(5)).await;
    live.voice_update(MEMBER, Some(EVENT_ROOM), Some(false));
    tokio::time::sleep(Duration::from_secs(130)).await;
    let (repaired_member, repairs) = {
        let att = attendance.lock().unwrap();
        let repairs: Vec<Duration> = att
            .repair_at
            .iter()
            .map(|at| at.saturating_duration_since(started))
            .collect();
        (att.open.contains(&MEMBER), repairs)
    };
    attendance.lock().unwrap().write_delay = None;
    drop(tx);
    handle.await.unwrap();
    assert!(
        repaired_member,
        "failed attendance write must heal during a 10 ms flood; repairs: {repairs:?}"
    );
    assert!(
        repairs.len() >= 3,
        "60-second attendance repair must run on time during a 130 s flood; got {repairs:?}"
    );
    assert!(
        repairs[0] <= Duration::from_secs(2),
        "first repair waited too long: {:?}",
        repairs[0]
    );
    for pair in repairs.windows(2) {
        let gap = pair[1].saturating_sub(pair[0]);
        assert!(
            gap <= Duration::from_secs(62),
            "repair interval exceeded 62 s ({gap:?}) across {repairs:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn fast_inbox_flood_still_runs_due_timer_and_maintenance() {
    let (live, store, http, _) = fixture();
    let creators = Arc::clone(&store.creators);
    let mut worker = GuildRoomWorker::load(live, store, http).await.unwrap();
    creators
        .lock()
        .unwrap()
        .push(CreatorChannel::new(GUILD, 201));
    let (tx, rx) = mpsc::unbounded_channel();
    tx.send(ActorCommand::RefreshCreators).unwrap();
    send_churn(&tx, CHURN_BASE, 64);
    let (probe_tx, probe_rx) = oneshot::channel();
    tx.send(ActorCommand::CreatorsProbe(probe_tx)).unwrap();
    let found = tokio::select! {
        () = run_actor(&mut worker, rx, Duration::from_millis(250)) => {
            panic!("the actor stopped");
        }
        ids = probe_rx => ids.expect("creators probe reply"),
    };
    assert!(
        found.contains(&201),
        "maintenance must merge the refreshed creator during a fast inbox flood: {found:?}"
    );
}

#[test]
fn scheduler_bounds_every_branch_across_all_reachable_orders() {
    #[derive(Clone, Copy, PartialEq, Eq, Hash)]
    struct Node {
        scheduler: ActorScheduler,
        inbox_due: bool,
        timer_due: bool,
    }

    fn is_due(node: Node, branch: ActorBranch) -> bool {
        match branch {
            ActorBranch::Inbox => node.inbox_due,
            ActorBranch::Dispatch => node.scheduler.dispatch_ready,
            ActorBranch::Maintenance => node.scheduler.maintenance_ready,
            ActorBranch::Timer => node.timer_due,
        }
    }

    fn step_edges(node: Node) -> Vec<(Option<ActorBranch>, Node)> {
        let picked = node.scheduler.next_turn(node.inbox_due, node.timer_due);
        let mut out = Vec::new();
        match picked {
            Some(ActorBranch::Inbox) => {
                for next_inbox in [false, true] {
                    for accepted in [false, true] {
                        for tick_elapsed in [false, true] {
                            let mut next = node.scheduler;
                            next.record_inbox(accepted);
                            out.push((
                                picked,
                                Node {
                                    scheduler: next,
                                    inbox_due: next_inbox,
                                    timer_due: node.timer_due || tick_elapsed,
                                },
                            ));
                        }
                    }
                }
            }
            Some(ActorBranch::Dispatch) => {
                for progressed in [false, true] {
                    for new_pair in [false, true] {
                        for arrival in [false, true] {
                            for tick_elapsed in [false, true] {
                                let mut next = node.scheduler;
                                next.record_dispatch(progressed, new_pair);
                                out.push((
                                    picked,
                                    Node {
                                        scheduler: next,
                                        inbox_due: node.inbox_due || arrival,
                                        timer_due: node.timer_due || tick_elapsed,
                                    },
                                ));
                            }
                        }
                    }
                }
            }
            Some(ActorBranch::Maintenance) => {
                for arrival in [false, true] {
                    for tick_elapsed in [false, true] {
                        let mut next = node.scheduler;
                        next.record_maintenance();
                        out.push((
                            picked,
                            Node {
                                scheduler: next,
                                inbox_due: node.inbox_due || arrival,
                                timer_due: node.timer_due || tick_elapsed,
                            },
                        ));
                    }
                }
            }
            Some(ActorBranch::Timer) => {
                for has_pending in [false, true] {
                    for arrival in [false, true] {
                        for tick_elapsed in [false, true] {
                            let mut next = node.scheduler;
                            next.record_timer(has_pending);
                            out.push((
                                picked,
                                Node {
                                    scheduler: next,
                                    inbox_due: node.inbox_due || arrival,
                                    timer_due: tick_elapsed,
                                },
                            ));
                        }
                    }
                }
            }
            None => {
                for arrival in [false, true] {
                    for tick_elapsed in [false, true] {
                        if arrival || tick_elapsed {
                            out.push((
                                None,
                                Node {
                                    scheduler: node.scheduler,
                                    inbox_due: node.inbox_due || arrival,
                                    timer_due: node.timer_due || tick_elapsed,
                                },
                            ));
                        }
                    }
                }
            }
        }
        out
    }

    let mut index = HashMap::new();
    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    let mut queue = VecDeque::new();

    for inbox_due in [false, true] {
        for dispatch_ready in [false, true] {
            let mut scheduler = ActorScheduler::new();
            scheduler.dispatch_ready = dispatch_ready;
            let start = Node {
                scheduler,
                inbox_due,
                timer_due: true,
            };
            if let std::collections::hash_map::Entry::Vacant(slot) = index.entry(start) {
                let id = nodes.len();
                slot.insert(id);
                nodes.push(start);
                edges.push(Vec::new());
                queue.push_back(id);
            }
        }
    }

    while let Some(id) = queue.pop_front() {
        let node = nodes[id];
        let picked = node.scheduler.next_turn(node.inbox_due, node.timer_due);
        if node.scheduler.complete_join_pair {
            let expected = if node.inbox_due && node.scheduler.next_branch == ActorBranch::Inbox {
                ActorBranch::Inbox
            } else {
                ActorBranch::Dispatch
            };
            assert_eq!(
                picked,
                Some(expected),
                "only a bounded inbox drain may precede the move"
            );
        }
        if node.scheduler.maintenance_ready {
            assert_ne!(
                picked,
                Some(ActorBranch::Timer),
                "timer must never preempt already-due maintenance"
            );
        }
        if node.inbox_due
            || node.scheduler.dispatch_ready
            || node.scheduler.maintenance_ready
            || node.timer_due
        {
            assert!(picked.is_some(), "due work must never wait for idle wake");
        }
        for (branch, next) in step_edges(node) {
            let next_id = match index.entry(next) {
                std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                std::collections::hash_map::Entry::Vacant(slot) => {
                    let next_id = nodes.len();
                    slot.insert(next_id);
                    nodes.push(next);
                    edges.push(Vec::new());
                    queue.push_back(next_id);
                    next_id
                }
            };
            edges[id].push((branch, next_id));
        }
    }

    let max_inbox = usize::from(VOICE_ACTOR_MAX_CONSECUTIVE_INBOX_TURNS);
    // A create and its move can each follow at most one inbox drain.
    let pair = 2 * (max_inbox + 1);
    let limits = [
        (ActorBranch::Inbox, 3),
        (ActorBranch::Dispatch, 2 * max_inbox + 2),
        (ActorBranch::Maintenance, pair),
        (ActorBranch::Timer, pair + 1 + max_inbox),
    ];

    for (branch, expected_limit) in limits {
        let mut adj = vec![Vec::new(); nodes.len()];
        let mut indegree = vec![0usize; nodes.len()];
        for (u, outgoing) in edges.iter().enumerate() {
            if !is_due(nodes[u], branch) {
                continue;
            }
            for &(picked, v) in outgoing {
                if picked != Some(branch) {
                    adj[u].push(v);
                    indegree[v] += 1;
                }
            }
        }
        let mut topo = VecDeque::new();
        for (id, &deg) in indegree.iter().enumerate() {
            if deg == 0 {
                topo.push_back(id);
            }
        }
        let mut visited = 0usize;
        let mut dist = vec![0usize; nodes.len()];
        let mut max_wait = 0usize;
        while let Some(u) = topo.pop_front() {
            visited += 1;
            for &v in &adj[u] {
                let candidate = dist[u] + 1;
                dist[v] = dist[v].max(candidate);
                max_wait = max_wait.max(candidate);
                indegree[v] -= 1;
                if indegree[v] == 0 {
                    topo.push_back(v);
                }
            }
        }
        assert_eq!(
            visited,
            nodes.len(),
            "{branch:?} has a starvation cycle in the reachable state graph"
        );
        assert_eq!(
            max_wait, expected_limit,
            "worst-case wait for {branch:?} changed from {expected_limit} to {max_wait}"
        );
    }
}

async fn slow_joins(
    joins: u64,
    displays: usize,
) -> (
    VoiceRuntime<Store, Http>,
    Trace,
    tokio::task::JoinHandle<()>,
) {
    let (live, store, mut http, trace) = fixture();
    http.join_delay = Some(Duration::from_millis(300));
    let mut worker = GuildRoomWorker::load(live.clone(), store, http)
        .await
        .unwrap();
    let runtime = test_runtime(trace.clone());
    let (tx, rx) = mpsc::unbounded_channel();
    let backpressure = ActorInboxBackpressure::default();
    runtime.actors.lock().unwrap().insert(
        GUILD,
        GuildActor {
            live,
            tx,
            backpressure: backpressure.clone(),
        },
    );
    for member in MEMBER..MEMBER + joins {
        assert!(runtime.voice_frame(GUILD, member, Some(CREATOR), Some(false), "room".to_owned()));
    }
    send_churn(&runtime.live_actor(GUILD).unwrap().tx, CHURN_BASE, displays);
    let handle = tokio::spawn(async move {
        run_actor_with_limits(
            &mut worker,
            rx,
            Duration::from_millis(250),
            ActorLimits::default(),
            &backpressure,
        )
        .await;
    });
    (runtime, trace, handle)
}

#[tokio::test(start_paused = true)]
async fn room_access_replies_during_slow_joins() {
    for displays in [0, 230] {
        let (runtime, trace, handle) = slow_joins(5, displays).await;
        tokio::time::sleep(Duration::from_millis(10)).await;
        let started = tokio::time::Instant::now();
        let reply = runtime
            .run_room_access(GUILD, MEMBER, false, PageArg::Missing)
            .await;
        assert!(
            reply.is_some(),
            "room access with {displays} displays timed out after {:?}",
            started.elapsed()
        );
        assert!(started.elapsed() < Duration::from_secs(2));
        drop(runtime);
        handle.await.unwrap();
        assert!(
            trace.lock().unwrap().iter().any(|entry| entry == "create"),
            "expected a delayed create to run during room-access test ({displays} displays)"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn closing_during_slow_joins_finishes_only_the_in_flight_create() {
    let (runtime, trace, handle) = slow_joins(5, 0).await;
    tokio::time::sleep(Duration::from_millis(10)).await;
    drop(runtime);
    let started = tokio::time::Instant::now();
    handle.await.unwrap();
    assert_eq!(started.elapsed(), Duration::from_millis(290));
    let calls = trace.lock().unwrap().clone();
    assert!(
        calls.iter().any(|entry| entry == "create"),
        "calls: {calls:?}"
    );
    assert!(
        !calls.iter().any(|entry| entry.starts_with("move")),
        "shutdown must not dispatch queued moves: {calls:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn slow_joins_leave_inbox_capacity_for_the_next_member() {
    let (runtime, trace, handle) = slow_joins(5, 0).await;
    let actor = runtime.live_actor(GUILD).unwrap();
    tokio::time::sleep(Duration::from_millis(10)).await;
    for member_id in CHURN_BASE..CHURN_BASE + 256 {
        assert!(actor.try_send_command(ActorCommand::Display {
            member_id,
            display: "display".to_owned(),
        }));
        tokio::time::sleep(Duration::from_millis(8)).await;
    }
    let accepted = runtime.voice_frame(
        GUILD,
        MEMBER + 5,
        Some(CREATOR),
        Some(false),
        "sixth".to_owned(),
    );
    tokio::time::sleep(Duration::from_secs(8)).await;
    let dropped = actor.backpressure.overflow_dropped.load(Ordering::Relaxed);
    let calls = trace.lock().unwrap().clone();
    assert!(
        accepted && dropped == 0,
        "dropped {dropped}, calls {calls:?}"
    );
    for member in MEMBER..MEMBER + 6 {
        let prefix = format!("move:{member}:");
        assert_eq!(
            calls
                .iter()
                .filter(|call| call.starts_with(&prefix))
                .count(),
            1
        );
    }
    drop(actor);
    drop(runtime);
    handle.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn slow_joins_keep_fifo_probe_latency_within_base() {
    for (joins, displays, budget_ms) in [(0, 0, 0), (5, 0, 300), (5, 230, 2000)] {
        for offset in [10, 25, 50, 75, 100, 125, 150, 200, 250] {
            let (runtime, trace, handle) = slow_joins(joins, displays).await;
            tokio::time::sleep(Duration::from_millis(offset)).await;
            let actor = runtime.live_actor(GUILD).unwrap();
            let started = tokio::time::Instant::now();
            assert!(runtime.voice_frame(
                GUILD,
                MEMBER + 6,
                Some(CREATOR),
                Some(false),
                "new".to_owned()
            ));
            assert!(runtime.voice_frame(GUILD, MEMBER + 6, None, Some(false), String::new()));
            let (reply, rx) = oneshot::channel();
            actor
                .tx
                .send(ActorCommand::RoomAccess {
                    actor_id: MEMBER,
                    is_admin: false,
                    page: PageArg::Missing,
                    reply,
                })
                .unwrap();
            rx.await.unwrap();
            let elapsed = started.elapsed();
            assert!(
                elapsed <= Duration::from_millis(u64::saturating_sub(budget_ms, offset)),
                "{joins} joins, {displays} displays, offset {offset} ms took {elapsed:?}"
            );
            drop(actor);
            drop(runtime);
            handle.await.unwrap();
            if joins > 0 {
                assert!(
                    trace.lock().unwrap().iter().any(|entry| entry == "create"),
                    "expected a delayed create to run ({joins} joins, {displays} displays, offset {offset} ms)"
                );
            }
        }
    }
}
