
// ---- release reviewer probes for #3659 (never part of a pull request) ----
fn rv_message(id: u64, member: u64) -> Message {
    let mut input = message(id, "!faq");
    input.author.id = Id::new(member);
    input
}

/// An attempt of `member` that a stopped process left `age` seconds ago.
async fn rv_left(pool: &sqlx::PgPool, id: u64, member: u64, age: f64, started: bool) {
    let now = two_bot_core::now_iso();
    assert!(store::queue_text_attempt(pool, "2222", &member.to_string(), "faq", id, &now).await.unwrap());
    sqlx::query("UPDATE automation_audit_log SET created_at = created_at - make_interval(secs => $2) WHERE id = $1")
        .bind(format!("custom:text:attempt:{id}")).bind(age).execute(pool).await.unwrap();
    if started {
        assert!(store::start_text_attempt(pool, id).await.unwrap());
    }
}

/// Six members at once, nothing held back: each has an answered command, a waiting one that
/// Discord repeats three times, and a newer one. Ten restarts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rv_six_members_after_a_restart() {
    let db = lane_database().await;
    let mock = Arc::new(MockRest::start(vec![], ScriptedResponse::json(200, json!({"id": "9000"}))).await);
    let mut sums = std::collections::BTreeMap::<String, u32>::new();
    let mut twice = 0;
    for round in 0..10u64 {
        let base = 500_000 + round * 1_000;
        for m in 0..6 {
            let id = base + m * 10;
            rv_left(db.pool(), id, 70_000 + m, 40.0, true).await;
            rv_left(db.pool(), id + 1, 70_000 + m, 30.0, false).await;
        }
        let pool = db.independent_pool().await.unwrap();
        let bot = runtime(pool.clone(), &mock, true);
        let sent = mock.requests().len();
        let mut all = Vec::new();
        for m in 0..6 {
            let bot = bot.clone();
            all.push(tokio::spawn(async move {
                let id = base + m * 10;
                let s = |n: u64| say(&bot, rv_message(id + n, 70_000 + m));
                tokio::join!(s(0), s(1), s(1), s(1), s(2))
            }));
        }
        for one in all { one.await.unwrap(); }
        let nonces: Vec<u64> = bodies(&mock)[sent..].iter().map(|b| b["nonce"].as_u64().unwrap()).collect();
        for m in 0..6 {
            let id = base + m * 10;
            let count = |n| nonces.iter().filter(|x| **x == id + n).count();
            let got = (count(0), count(1), count(2));
            twice += usize::from(got.0 + got.1 + got.2 > 1);
            *sums.entry(format!("answered={} waiting={} newer={}", got.0, got.1, got.2)).or_default() += 1;
        }
        pool.close().await;
        for _ in 0..10 { age_stored_attempts(db.pool()).await; }
    }
    println!("RV restart sends-per-member {sums:?} more-than-one={twice}");
    assert_eq!(twice, 0);
    assert_eq!(sums.into_iter().collect::<Vec<_>>(), [("answered=0 waiting=1 newer=0".to_owned(), 60)]);
    db.close().await.unwrap();
}

/// How many commands wait, and for how long, while the locks of `members` are held.
async fn rv_flood(db: &two_bot_testsupport::TestDatabase, bot: &CustomCommandRuntime, base: u64, members: u64, each: u64) -> (usize, usize, usize, u128) {
    let mut stuck = db.pool().begin().await.unwrap();
    for m in 0..members {
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("custom:text:attempt:2222:{}", base + m)).execute(&mut *stuck).await.unwrap();
    }
    let mut all = Vec::new();
    for n in 0..each { for m in 0..members {
        let bot = bot.clone();
        all.push(tokio::spawn(async move {
            let start = std::time::Instant::now();
            let got = say(&bot, rv_message(base * 100 + m * 20 + n, base + m)).await;
            (got, start.elapsed().as_millis())
        }));
    } tokio::time::sleep(Duration::from_millis(40)).await; }
    tokio::time::sleep(Duration::from_millis(5_600)).await;
    stuck.commit().await.unwrap();
    let (mut at_once, mut waited, mut delivered, mut longest) = (0, 0, 0, 0);
    for one in all { match one.await.unwrap() {
        (Ok(TextCommandOutcome::Delivered), _) => delivered += 1,
        (Ok(TextCommandOutcome::CoolingDown), ms) if ms < 1_000 => at_once += 1,
        (Ok(TextCommandOutcome::CoolingDown), ms) => { waited += 1; longest = longest.max(ms); }
        other => panic!("{other:?}"),
    } }
    (at_once, waited, delivered, longest)
}

/// At most 8 wait for one member and 32 in total, for 5 s, and every place comes back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rv_waiting_is_bounded_and_given_back() {
    let db = lane_database().await;
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!({"id": "9000"}))).await;
    let options = db.pool().connect_options().as_ref().clone().options([("statement_timeout", "15000ms")]);
    let pool = PgPoolOptions::new().max_connections(12).connect_with(options).await.unwrap();
    let bot = runtime(pool.clone(), &mock, true);
    let mut seen = Vec::new();
    for (base, members, each) in [(81_000, 1, 12), (82_000, 5, 9), (83_000, 5, 9), (84_000, 1, 12)] {
        let got = rv_flood(&db, &bot, base, members, each).await;
        println!("RV bound members={members} each={each} refused-at-once={} waited={} delivered={} longest-wait-ms={}", got.0, got.1, got.2, got.3);
        assert!(got.3 < 5_500, "{got:?}");
        seen.push((got.0, got.1, got.2));
    }
    assert_eq!(seen, [(3, 8, 1), (8, 32, 5), (8, 32, 5), (3, 8, 1)]);
    let mut nonces: Vec<_> = bodies(&mock).iter().map(|b| b["nonce"].as_u64().unwrap()).collect();
    let all = nonces.len(); nonces.sort_unstable(); nonces.dedup();
    assert_eq!((all, nonces.len()), (12, 12));
    pool.close().await;
    db.close().await.unwrap();
}

/// One member's stuck and then refused lookup leaves another member's command alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rv_a_refusal_stays_with_its_member() {
    use TextCommandOutcome::{CoolingDown, Delivered};
    let db = lane_database().await;
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!({"id": "9000"}))).await;
    let bot = runtime(db.independent_pool().await.unwrap(), &mock, true);
    rv_left(db.pool(), 900_000, 91_000, 1.0, true).await;
    let mut stuck = db.pool().begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind("custom:text:attempt:2222:91000").execute(&mut *stuck).await.unwrap();
    let after = |ms: u64, id: u64, member: u64| { let bot = bot.clone(); async move {
        tokio::time::sleep(Duration::from_millis(ms)).await;
        let start = std::time::Instant::now();
        let got = say(&bot, rv_message(id, member)).await.unwrap();
        (got, start.elapsed().as_millis())
    } };
    let (a, a2, b, b2, ()) = tokio::join!(
        after(0, 900_001, 91_000), after(100, 900_002, 91_000),
        after(200, 900_011, 92_000), after(400, 900_012, 92_000),
        async { tokio::time::sleep(Duration::from_millis(1_500)).await; stuck.commit().await.unwrap(); },
    );
    println!("RV cross a={a:?} a2={a2:?} b={b:?} b2={b2:?}");
    assert_eq!((a.0, a2.0, b.0, b2.0), (CoolingDown, CoolingDown, Delivered, CoolingDown));
    assert!(b.1 < 1_000, "the other member waited {} ms", b.1);
    db.close().await.unwrap();
}
