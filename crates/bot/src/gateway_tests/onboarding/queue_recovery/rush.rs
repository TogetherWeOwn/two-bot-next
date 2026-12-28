//! More choices at once than the bot keeps open. The connection stays up, whoever
//! hurries pays for it, and everybody else is served.

use super::*;

const RUSH: u64 = 40;
/// Discord takes this long to accept a callback, so no choice ends while the rush arrives.
const ACCEPTED_IN: Duration = Duration::from_millis(1500);

/// The first answers to the choices, by the ID of the choice.
#[derive(Default)]
struct Callbacks {
    opened: Vec<u64>,
    told: Vec<u64>,
}

struct Rush {
    bench: Bench,
    callbacks: Arc<Mutex<Callbacks>>,
}

impl Rush {
    async fn new() -> Self {
        let mut bench = Bench::new().await;
        let callbacks = Arc::new(Mutex::new(Callbacks::default()));
        let (world, seen) = (bench.world.clone(), callbacks.clone());
        bench.mock = MockRest::with_responder(move |request| {
            let Some(path) = request.path.strip_suffix("/callback") else {
                return answer(&world.lock().unwrap(), request);
            };
            let id = path.rsplit_once("/token-").unwrap().1.parse().unwrap();
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(body["data"]["flags"], 64, "only the member sees it");
            let mut callbacks = seen.lock().unwrap();
            match body["type"].as_u64() {
                Some(5) => callbacks.opened.push(id),
                Some(4) => callbacks.told.push(id),
                other => panic!("callback of type {other:?}"),
            }
            ScriptedResponse::status(204).delayed(ACCEPTED_IN)
        })
        .await;
        Self { bench, callbacks }
    }

    /// The choices that the bot opened, and those whose member it told to wait.
    fn callbacks(&self) -> (Vec<u64>, Vec<u64>) {
        let mut callbacks = self.callbacks.lock().unwrap();
        callbacks.opened.sort_unstable();
        callbacks.told.sort_unstable();
        (callbacks.opened.clone(), callbacks.told.clone())
    }

    async fn running(&self, seq: i64) {
        let state = "SELECT state FROM gateway_onboarding_jobs WHERE seq = $1";
        loop {
            let state: Option<String> = sqlx::query_scalar(state)
                .bind(seq)
                .fetch_optional(self.bench.db.pool())
                .await
                .unwrap();
            match state.as_deref() {
                Some("running") => return,
                None | Some("pending") => tokio::time::sleep(Duration::from_millis(5)).await,
                other => panic!("the choice has ended: {other:?}"),
            }
        }
    }

    /// Wait until the job of this event ends, which needs the gateway to keep running.
    async fn completed(&self, runner: &mut Runner, seq: u64) {
        let settled = tokio::select! {
            stopped = &mut runner.task => panic!("the gateway stopped: {stopped:?}"),
            settled = self.bench.settled(seq) => settled,
        };
        assert_eq!(settled, ("completed".into(), 1), "event {seq}");
    }
}

/// The sequence number is also the ID.
fn choice(seq: u64, member: u64) -> Value {
    let mut choice = component(seq, &seq.to_string(), &format!("token-{seq}"));
    choice["d"]["guild_id"] = json!(server().to_string());
    choice["d"]["authorizing_integration_owners"] = json!({"0":server().to_string()});
    choice["d"]["member"]["user"]["id"] = json!(member.to_string());
    choice
}

#[tokio::test]
async fn onboarding_queue_rush_of_one_member_leaves_everybody_else_alone() {
    let rush = Rush::new().await;
    let bench = &rush.bench;
    let result = bounded_by(2 * DEADLINE, async {
        let [hasty, other, joins, leaves] = [0, 1, 2, 3].map(|n| MEMBER + n);
        bench.store_welcomed_join(2, leaves, JOINED_AT).await;
        for member in [hasty, other, joins] {
            bench.world().here.insert(member, JOINED_AT);
        }
        let (ws, mut runner) = bench.start().await;
        ws.send(resumed(3)).await;
        wait_sequence(&bench.store(), 3).await;

        for seq in 4..7 {
            ws.send(choice(seq, hasty)).await;
        }
        // A choice that the bot works on still counts as open.
        rush.running(4).await;
        for seq in 7..4 + RUSH {
            ws.send(choice(seq, hasty)).await;
        }
        let next = 4 + RUSH;
        ws.send(choice(next, other)).await;
        ws.send(join(next + 1, joins, JOINED_AT)).await;
        ws.send(left(next + 2, leaves)).await;
        for seq in (4..7).chain(next..next + 3) {
            rush.completed(&mut runner, seq).await;
        }
        assert_eq!(rush.callbacks(), (vec![4, 5, 6, next], vec![7]));
        assert_eq!(bench.welcomed(), [joins]);
        assert_eq!(bench.goodbyes(), 1);
        assert_eq!(bench.sequence().await, next + 2);

        // Nothing of the rush is left that would hold up the next choice.
        ws.send(choice(next + 3, hasty)).await;
        rush.completed(&mut runner, next + 3).await;
        runner.stop().await;
    })
    .await;
    rush.bench.finish(result).await;
}

#[tokio::test]
async fn onboarding_queue_rush_of_many_members_answers_each_of_them() {
    let rush = Rush::new().await;
    let bench = &rush.bench;
    let result = bounded_by(3 * DEADLINE, async {
        for n in 0..RUSH {
            bench.world().here.insert(MEMBER + n, JOINED_AT);
        }
        let (ws, mut runner) = bench.start().await;
        ws.send(resumed(2)).await;
        wait_sequence(&bench.store(), 2).await;

        for n in 0..RUSH {
            ws.send(choice(3 + n, MEMBER + n)).await;
        }
        for seq in 3..35 {
            rush.completed(&mut runner, seq).await;
        }
        let all = 3..3 + RUSH;
        assert_eq!(
            rush.callbacks(),
            ((3..35).collect(), (35..all.end).collect())
        );

        ws.send(choice(all.end, MEMBER + RUSH - 1)).await;
        rush.completed(&mut runner, all.end).await;
        runner.stop().await;
    })
    .await;
    rush.bench.finish(result).await;
}

/// Each join and leave is one row, so there is no number of them that the bot refuses.
#[tokio::test]
async fn onboarding_queue_rush_of_joins_welcomes_everybody_who_stays() {
    let bench = Bench::new().await;
    let result = bounded_by(Duration::from_secs(60), async {
        let stays: Vec<u64> = (0..RUSH).map(|n| MEMBER + n).collect();
        for member in &stays {
            bench.world().here.insert(*member, JOINED_AT);
        }
        let (gone, last) = (MEMBER + RUSH, RUSH + 3);
        let (ws, mut runner) = bench.start().await;
        for (seq, member) in (2..).zip(stays.iter().chain([&gone])) {
            ws.send(join(seq, *member, JOINED_AT)).await;
        }
        ws.send(left(last, gone)).await;
        for seq in 2..=last {
            let settled = tokio::select! {
                stopped = &mut runner.task => panic!("the gateway stopped: {stopped:?}"),
                settled = bench.settled(seq) => settled,
            };
            assert_eq!(settled, ("completed".into(), 1), "event {seq}");
        }
        assert_eq!(bench.welcomed(), stays);
        assert_eq!(bench.goodbyes(), 1);
        let joined = [stays, vec![gone]].concat();
        assert_eq!(bench.recorded("member_join").await, joined);
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}
