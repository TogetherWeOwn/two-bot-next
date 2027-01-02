#![cfg(feature = "db")]
//! A write that Discord confirmed frees the shared send lane, and one that it
//! did not confirm keeps it (#3497). The PostgreSQL admission and the transport
//! are the real ones. Only Discord is a loopback double.
#[allow(dead_code)]
mod common;

use std::{sync::Arc, time::Duration};

use common::{MockRest, RestRequest, ScriptedResponse};
use serde_json::{json, Value};
use two_bot_core::{
    audit::delivery_nonce, leveling::RewardRolePlan, send_admission::PgSendAdmission,
};
use two_bot_discord::{
    executor::{StagingRevokeFence, TicketChannelRequest, TicketMessage},
    ActionExecutor, DiscordError, LanePolicy,
};
use two_bot_testsupport::TestDatabase;

const GUILD: u64 = 1545644954272137297;
const PRODUCTION: u64 = 326474832151838730;
const NEXT_CALL: &str = "/api/v10/channels/900/messages";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Write {
    GrantTwoRoles,
    RevokeTwoRoles,
    EditMessage,
    CreateTicketChannel,
    SetTicketPermission,
    PostTicketMessage,
    DeleteTicketChannel,
}
use Write::*;

const WRITES: [Write; 7] = [
    GrantTwoRoles,
    RevokeTwoRoles,
    EditMessage,
    CreateTicketChannel,
    SetTicketPermission,
    PostTicketMessage,
    DeleteTicketChannel,
];

impl Write {
    async fn send(self, rest: &ActionExecutor) -> Result<(), DiscordError> {
        let roles = || vec!["5555".to_owned(), "6666".to_owned()];
        match self {
            GrantTwoRoles | RevokeTwoRoles => {
                let mut plan = RewardRolePlan {
                    grant: roles(),
                    revoke: vec![],
                    grant_reason: "reached level 5".into(),
                    revoke_reason: Some("below level 5".into()),
                };
                if self == RevokeTwoRoles {
                    std::mem::swap(&mut plan.grant, &mut plan.revoke);
                }
                let fence = StagingRevokeFence::new(GUILD, PRODUCTION).ok();
                let (applied, failed, _) =
                    rest.execute_reward_roles(GUILD, 3333, &plan, fence).await?;
                match failed {
                    None => assert_eq!(applied, roles()),
                    Some((role, reason)) => {
                        return Err(DiscordError::Unavailable(format!("role {role}: {reason}")))
                    }
                }
                Ok(())
            }
            EditMessage => {
                rest.edit_message_with_components("600", "700", "edited", &[])
                    .await
            }
            CreateTicketChannel => rest
                .create_ticket_channel(
                    &TicketChannelRequest {
                        guild_id: &GUILD.to_string(),
                        category_id: "200",
                        staff_role_id: "300",
                        bot_id: "400",
                        opener_id: "500",
                        username: "member",
                        reservation_id: "reservation",
                    },
                    LanePolicy::FailFast,
                )
                .await
                .map(|id| assert_eq!(id, "600")),
            SetTicketPermission => {
                rest.set_ticket_opener_writes("600", "500", 0, 0, false)
                    .await
            }
            PostTicketMessage => rest
                .post_ticket_message(
                    "600",
                    TicketMessage::Claimed { staff_id: "300" },
                    LanePolicy::FailFast,
                )
                .await
                .map(|id| assert_eq!(id, "700")),
            DeleteTicketChannel => {
                rest.delete_ticket_channel("600", LanePolicy::FailFast)
                    .await
            }
        }
    }

    /// What Discord answers when it did the work.
    fn confirmed(self, request: &RestRequest) -> ScriptedResponse {
        match self {
            GrantTwoRoles | RevokeTwoRoles | SetTicketPermission => ScriptedResponse::status(204),
            EditMessage | PostTicketMessage => ScriptedResponse::json(200, json!({"id": "700"})),
            DeleteTicketChannel => ScriptedResponse::json(200, json!({"id": "600"})),
            CreateTicketChannel => {
                let asked: Value = serde_json::from_slice(&request.body).unwrap();
                let overwrites = &asked["permission_overwrites"];
                ScriptedResponse::json(
                    201,
                    json!({"id": "600", "guild_id": GUILD.to_string(), "type": 0,
                        "parent_id": "200", "topic": asked["topic"],
                        "permission_overwrites": overwrites}),
                )
            }
        }
    }
}

/// Answers the reads and the next call normally, and the write with `answer`.
async fn discord(
    answer: impl Fn(&RestRequest) -> ScriptedResponse + Send + Sync + 'static,
) -> MockRest {
    MockRest::with_responder(move |request| {
        let role = |id: &str, position| {
            json!({"id": id, "permissions": "268435456", "position": position, "managed": false})
        };
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v10/users/@me") => ScriptedResponse::json(200, json!({"id": "400"})),
            ("GET", path) if path.ends_with("/members/400") => {
                ScriptedResponse::json(200, json!({"roles": ["8888"]}))
            }
            ("GET", _) => ScriptedResponse::json(
                200,
                json!([
                    role(&GUILD.to_string(), 0),
                    role("5555", 1),
                    role("6666", 2),
                    role("8888", 9)
                ]),
            ),
            (_, NEXT_CALL) => ScriptedResponse::json(200, json!({"id": "901"})),
            _ => answer(request),
        }
    })
    .await
}

async fn database() -> TestDatabase {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("test bootstrap required");
    TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("disposable migrated fixture")
}

/// One of the bot's processes. Each write uses its own token, so its own lane.
fn process(db: &TestDatabase, discord: &MockRest, write: Write) -> ActionExecutor {
    let token = format!("made-up-{write:?}");
    let lane = PgSendAdmission::new(db.pool().clone(), &token).unwrap();
    ActionExecutor::with_admission(token, Some(discord.origin()), Arc::new(lane)).unwrap()
}

async fn next_call(rest: &ActionExecutor) -> Result<(), DiscordError> {
    rest.post_message("900", "next", None, LanePolicy::FailFast)
        .await
        .map(|_| ())
}

fn refused(result: &Result<(), DiscordError>) -> bool {
    matches!(result, Err(error) if error.is_admission_blocked())
}

fn writes_sent(discord: &MockRest) -> usize {
    let requests = discord.requests();
    let writes = requests.iter().filter(|r| r.method != "GET");
    writes.filter(|r| r.path != NEXT_CALL).count()
}

#[tokio::test]
async fn a_confirmed_write_lets_the_next_call_go_out() {
    let db = database().await;
    let mut problems = Vec::new();
    for write in WRITES {
        let discord = discord(move |request| write.confirmed(request)).await;
        let rest = process(&db, &discord, write);
        if let Err(error) = write.send(&rest).await {
            problems.push(format!("{write:?} failed: {error}"));
        }
        for (who, rest) in [
            ("the same process", rest),
            ("another process", process(&db, &discord, write)),
        ] {
            if let Err(error) = next_call(&rest).await {
                problems.push(format!("{write:?}, next call from {who}: {error}"));
            }
        }
        discord.shutdown().await;
    }
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
    db.close().await.unwrap();
}

#[tokio::test]
async fn an_unconfirmed_write_keeps_the_lane() {
    let db = database().await;
    let truncated = ScriptedResponse::json(200, json!({"id": "700"})).truncated_body();
    let unreadable = ScriptedResponse::json(200, json!("no receipt"));
    for (case, answer, writes) in [
        ("server error", ScriptedResponse::status(500), &WRITES[..]),
        ("cut off", truncated, &WRITES[..]),
        (
            "no receipt",
            unreadable,
            &[EditMessage, CreateTicketChannel, PostTicketMessage],
        ),
    ] {
        for write in writes {
            let answer = answer.clone();
            let discord = discord(move |_| answer.clone()).await;
            sqlx::query("DELETE FROM public.discord_send_admission")
                .execute(db.pool())
                .await
                .unwrap();
            let sent = write.send(&process(&db, &discord, *write)).await;
            assert!(sent.is_err(), "{write:?}, {case}: reported as done");
            let next = next_call(&process(&db, &discord, *write)).await;
            assert!(refused(&next), "{write:?}, {case}: {next:?}");
            assert_eq!(writes_sent(&discord), 1, "{write:?}, {case}: sent again");
            discord.shutdown().await;
        }
    }
    db.close().await.unwrap();
}

#[tokio::test]
async fn a_write_cut_short_keeps_the_lane_until_its_lease_ends() {
    let db = database().await;
    for write in WRITES {
        let discord =
            discord(move |request| write.confirmed(request).delayed(Duration::from_secs(30))).await;
        let rest = process(&db, &discord, write);
        let sending = tokio::spawn(async move { write.send(&rest).await });
        tokio::time::timeout(Duration::from_secs(5), async {
            while writes_sent(&discord) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the write reached Discord");
        sending.abort();
        assert!(sending.await.unwrap_err().is_cancelled());

        let restarted = process(&db, &discord, write);
        let next = next_call(&restarted).await;
        assert!(refused(&next), "{write:?}: {next:?}");
        sqlx::query(
            "UPDATE public.discord_send_admission SET in_flight_since_ms = in_flight_since_ms - $1",
        )
        .bind(two_bot_core::send_admission::IN_FLIGHT_LEASE_MS)
        .execute(db.pool())
        .await
        .unwrap();
        next_call(&restarted).await.expect("the lease ended");
        assert_eq!(writes_sent(&discord), 1, "{write:?}: sent again");
        discord.shutdown().await;
    }
    db.close().await.unwrap();
}

const LOCK_TOKEN_ROW_SQL: &str = "SELECT pg_backend_pid() FROM public.discord_send_admission \
    WHERE token_key = encode(\
        sha256(convert_to('two-bot-next/discord-bot-token/v1', 'UTF8') \
            || '\\x00'::bytea \
            || convert_to($1, 'UTF8')), \
        'hex'\
    ) FOR UPDATE";

const SETTLEMENT_BLOCKED_SQL: &str = "SELECT EXISTS(\
    SELECT 1 FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))\
)";

const MODERATION_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy)]
enum LockRelease {
    /// Hold the row lock across `call_started + hold_past`, after observing the
    /// settlement query block on our `FOR UPDATE` transaction.
    HoldPastDeadline(Duration),
    /// Hold the row lock until Postgres cancels the blocked settlement query
    /// via `statement_timeout`, bounded by `max_hold` after the reply is sent.
    WaitForStatementTimeout(Duration),
}

struct SlowSettlementDiscord {
    origin: String,
    write_requests: Arc<std::sync::atomic::AtomicUsize>,
    call_started: Arc<std::sync::OnceLock<tokio::time::Instant>>,
    reply_sent_at: Arc<std::sync::OnceLock<tokio::time::Instant>>,
    saw_blocked_settlement: Arc<std::sync::atomic::AtomicBool>,
    lock_released: tokio::sync::watch::Receiver<Option<tokio::time::Instant>>,
    task: tokio::task::JoinHandle<()>,
}

impl SlowSettlementDiscord {
    #[allow(clippy::too_many_arguments)]
    async fn start(
        lock_pool: sqlx::PgPool,
        observer_pool: sqlx::PgPool,
        token: String,
        expected_method: &'static str,
        reply_at: Duration,
        release: Option<LockRelease>,
        status: u16,
        body: &'static str,
    ) -> Self {
        use std::sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            OnceLock,
        };
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
            sync::watch,
            time::Instant,
        };

        let _ = two_bot_testsupport::rustls_provider().install_default();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let write_requests = Arc::new(AtomicUsize::new(0));
        let call_started = Arc::new(OnceLock::new());
        let reply_sent_at = Arc::new(OnceLock::new());
        let saw_blocked_settlement = Arc::new(AtomicBool::new(false));
        let (lock_released_tx, lock_released) = watch::channel(None);
        let seen = Arc::clone(&write_requests);
        let started_srv = Arc::clone(&call_started);
        let sent_srv = Arc::clone(&reply_sent_at);
        let blocked_srv = Arc::clone(&saw_blocked_settlement);
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let lock_pool = lock_pool.clone();
                let observer_pool = observer_pool.clone();
                let token = token.clone();
                let seen = Arc::clone(&seen);
                let started_srv = Arc::clone(&started_srv);
                let sent_srv = Arc::clone(&sent_srv);
                let blocked_srv = Arc::clone(&blocked_srv);
                let lock_released_tx = lock_released_tx.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0_u8; 4096];
                    let mut header_end = None;
                    let mut content_length = 0usize;
                    loop {
                        let Ok(read) = socket.read(&mut chunk).await else {
                            return;
                        };
                        if read == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..read]);
                        if header_end.is_none() {
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                header_end = Some(pos + 4);
                                let headers = String::from_utf8_lossy(&buf[..pos]);
                                for line in headers.lines().skip(1) {
                                    if let Some((k, v)) = line.split_once(':') {
                                        if k.eq_ignore_ascii_case("content-length") {
                                            content_length = v.trim().parse().unwrap_or(0);
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(end) = header_end {
                            if buf.len() >= end + content_length {
                                break;
                            }
                        }
                    }
                    let first_line = String::from_utf8_lossy(&buf)
                        .lines()
                        .next()
                        .unwrap_or("")
                        .to_owned();
                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let path = parts.next().unwrap_or("");
                    if path == NEXT_CALL {
                        let next_body = r#"{"id":"901"}"#;
                        let reply = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{next_body}",
                            next_body.len()
                        );
                        let _ = socket.write_all(reply.as_bytes()).await;
                        return;
                    }
                    if method == expected_method {
                        let n = seen.fetch_add(1, Ordering::SeqCst);
                        let origin = started_srv.get().copied().unwrap_or_else(Instant::now);
                        let lock = if n == 0 && release.is_some() {
                            let mut tx = lock_pool.begin().await.unwrap();
                            let (pid,): (i32,) = sqlx::query_as(LOCK_TOKEN_ROW_SQL)
                                .bind(&token)
                                .fetch_one(&mut *tx)
                                .await
                                .expect("admitted send-lane row must be present before reply");
                            Some((tx, pid))
                        } else {
                            None
                        };
                        if !reply_at.is_zero() {
                            tokio::time::sleep_until(origin + reply_at).await;
                        }
                        let reply = if status == 204 {
                            "HTTP/1.1 204 No Content\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                                .to_owned()
                        } else {
                            format!(
                                "HTTP/1.1 {status} OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                                body.len()
                            )
                        };
                        let _ = socket.write_all(reply.as_bytes()).await;
                        let _ = socket.shutdown().await;
                        let sent_at = Instant::now();
                        let _ = sent_srv.set(sent_at);

                        if let (Some((tx, lock_pid)), Some(policy)) = (lock, release) {
                            match policy {
                                LockRelease::HoldPastDeadline(hold_past) => {
                                    let release_at = origin + hold_past;
                                    while Instant::now() < release_at {
                                        let (blocked,): (bool,) =
                                            sqlx::query_as(SETTLEMENT_BLOCKED_SQL)
                                                .bind(lock_pid)
                                                .fetch_one(&observer_pool)
                                                .await
                                                .unwrap();
                                        if blocked {
                                            blocked_srv.store(true, Ordering::SeqCst);
                                            break;
                                        }
                                        tokio::time::sleep(Duration::from_millis(25)).await;
                                    }
                                    tokio::time::sleep_until(release_at).await;
                                    let _ = tx.commit().await;
                                    let _ = lock_released_tx.send(Some(Instant::now()));
                                }
                                LockRelease::WaitForStatementTimeout(max_hold) => {
                                    let deadline = sent_at + max_hold;
                                    while Instant::now() < deadline {
                                        let (blocked,): (bool,) =
                                            sqlx::query_as(SETTLEMENT_BLOCKED_SQL)
                                                .bind(lock_pid)
                                                .fetch_one(&observer_pool)
                                                .await
                                                .unwrap();
                                        if blocked {
                                            blocked_srv.store(true, Ordering::SeqCst);
                                            break;
                                        }
                                        tokio::time::sleep(Duration::from_millis(25)).await;
                                    }
                                    if blocked_srv.load(Ordering::SeqCst) {
                                        while Instant::now() < deadline {
                                            let (blocked,): (bool,) =
                                                sqlx::query_as(SETTLEMENT_BLOCKED_SQL)
                                                    .bind(lock_pid)
                                                    .fetch_one(&observer_pool)
                                                    .await
                                                    .unwrap();
                                            if !blocked {
                                                break;
                                            }
                                            tokio::time::sleep(Duration::from_millis(50)).await;
                                        }
                                    } else {
                                        tokio::time::sleep_until(deadline).await;
                                    }
                                    let _ = tx.commit().await;
                                    let _ = lock_released_tx.send(Some(Instant::now()));
                                }
                            }
                        }
                    }
                });
            }
        });
        Self {
            origin,
            write_requests,
            call_started,
            reply_sent_at,
            saw_blocked_settlement,
            lock_released,
            task,
        }
    }

    fn arm_call_start(&self) -> tokio::time::Instant {
        let now = tokio::time::Instant::now();
        let _ = self.call_started.set(now);
        now
    }

    fn assert_crossed_deadline(&self, label: &str, started: tokio::time::Instant) {
        let deadline = started + MODERATION_TIMEOUT;
        let sent_at = *self
            .reply_sent_at
            .get()
            .expect("confirmed reply timestamp must be recorded");
        assert!(
            sent_at < deadline,
            "{label}: Discord confirmation ({:?}) must precede 5 s deadline",
            sent_at.saturating_duration_since(started)
        );
        assert!(
            self.saw_blocked_settlement
                .load(std::sync::atomic::Ordering::SeqCst),
            "{label}: settlement query must block on the locked row after confirmation"
        );
        assert!(
            started.elapsed() >= MODERATION_TIMEOUT,
            "{label}: call finished in {:?} before crossing 5 s deadline",
            started.elapsed()
        );
    }

    async fn wait_lock_released(&self) -> tokio::time::Instant {
        let mut rx = self.lock_released.clone();
        let guard = rx
            .wait_for(Option::is_some)
            .await
            .expect("lock release signal dropped");
        guard.expect("lock release timestamp present")
    }

    fn writes(&self) -> usize {
        self.write_requests
            .load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Drop for SlowSettlementDiscord {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn warm_pool(pool: &sqlx::PgPool) {
    let (c0, c1, c2) = tokio::join!(pool.acquire(), pool.acquire(), pool.acquire());
    drop((c0.unwrap(), c1.unwrap(), c2.unwrap()));
}

#[tokio::test]
async fn confirmed_kick_audit_mirror_and_self_role_survive_slow_settlement_crossing_timeout() {
    use two_bot_core::{audit_mirror::AuditMirror, KickOutcome};

    let db = database().await;
    let observer_pool = db.pool().clone();
    let lock_pool = db.independent_pool().await.unwrap();
    let admission_pool = db.independent_pool().await.unwrap();
    tokio::join!(warm_pool(&lock_pool), warm_pool(&admission_pool));
    let cases = [
        (
            "fast_reply_long_lock",
            Duration::from_millis(1_500),
            LockRelease::HoldPastDeadline(Duration::from_millis(5_300)),
            true,
        ),
        (
            "late_reply_short_lock",
            Duration::from_millis(2_500),
            LockRelease::HoldPastDeadline(Duration::from_millis(5_300)),
            true,
        ),
        (
            "fast_reply_stmt_timeout_lock",
            Duration::from_millis(500),
            LockRelease::WaitForStatementTimeout(Duration::from_millis(6_500)),
            false,
        ),
    ];

    for (label, reply_at, release, expects_free) in cases {
        let kick_run = {
            let pool = admission_pool.clone();
            let lock_pool = lock_pool.clone();
            let observer_pool = observer_pool.clone();
            async move {
                let token = format!("made-up-slow-kick-{label}");
                let discord = SlowSettlementDiscord::start(
                    lock_pool,
                    observer_pool,
                    token.clone(),
                    "DELETE",
                    reply_at,
                    Some(release),
                    204,
                    "",
                )
                .await;
                let lane = PgSendAdmission::new(pool.clone(), &token).unwrap();
                let rest = ActionExecutor::with_admission(
                    token.clone(),
                    Some(discord.origin.clone()),
                    Arc::new(lane),
                )
                .unwrap();

                let started = discord.arm_call_start();
                let result = rest
                    .kick_paced_guarded(
                        &GUILD.to_string(),
                        "3333",
                        "slow settlement regression",
                        |_| async { Ok::<(), std::convert::Infallible>(()) },
                    )
                    .await
                    .unwrap();

                assert_eq!(result.outcome, KickOutcome::Kicked, "{label}: {result:?}");
                assert_eq!(result.status, Some(204), "{label}");
                assert_eq!(result.attempts, 1, "{label}");
                assert_eq!(discord.writes(), 1, "{label}: must send exactly one DELETE");
                discord.assert_crossed_deadline(label, started);
                let released = discord.wait_lock_released().await;
                assert!(
                    released > started + MODERATION_TIMEOUT,
                    "{label}: row lock must remain held past 5 s deadline"
                );

                let follow_up_lane = PgSendAdmission::new(pool, &token).unwrap();
                let follow_up = ActionExecutor::with_admission(
                    token,
                    Some(discord.origin.clone()),
                    Arc::new(follow_up_lane),
                )
                .unwrap();
                let next = next_call(&follow_up).await;
                if expects_free {
                    assert!(
                        next.is_ok(),
                        "{label}: lane must be free after settlement: {next:?}"
                    );
                } else {
                    assert!(
                        refused(&next),
                        "{label}: failed settlement must keep lane held: {next:?}"
                    );
                }
            }
        };

        let audit_run = {
            let pool = admission_pool.clone();
            let lock_pool = lock_pool.clone();
            let observer_pool = observer_pool.clone();
            async move {
                let token = format!("made-up-slow-audit-{label}");
                let discord = SlowSettlementDiscord::start(
                    lock_pool,
                    observer_pool,
                    token.clone(),
                    "POST",
                    reply_at,
                    Some(release),
                    200,
                    r#"{"id":"700"}"#,
                )
                .await;
                let lane = PgSendAdmission::new(pool.clone(), &token).unwrap();
                let rest = ActionExecutor::with_admission(
                    token.clone(),
                    Some(discord.origin.clone()),
                    Arc::new(lane),
                )
                .unwrap();

                let message_id = delivery_nonce(&discord.origin);
                let started = discord.arm_call_start();
                let posted = rest
                    .post_mirror_checked("600", "audit entry", &message_id, async {
                        Ok::<(), std::convert::Infallible>(())
                    })
                    .await
                    .unwrap();

                assert_eq!(posted, Ok("700".to_owned()), "{label}: {posted:?}");
                assert_eq!(
                    discord.writes(),
                    1,
                    "{label}: must send exactly one audit POST"
                );
                discord.assert_crossed_deadline(label, started);
                let released = discord.wait_lock_released().await;
                assert!(
                    released > started + MODERATION_TIMEOUT,
                    "{label}: row lock must remain held past 5 s deadline"
                );

                let follow_up_lane = PgSendAdmission::new(pool, &token).unwrap();
                let follow_up = ActionExecutor::with_admission(
                    token,
                    Some(discord.origin.clone()),
                    Arc::new(follow_up_lane),
                )
                .unwrap();
                let next = next_call(&follow_up).await;
                if expects_free {
                    assert!(
                        next.is_ok(),
                        "{label}: lane must be free after settlement: {next:?}"
                    );
                } else {
                    assert!(
                        refused(&next),
                        "{label}: failed settlement must keep lane held: {next:?}"
                    );
                }
            }
        };

        let self_role_run = {
            let pool = admission_pool.clone();
            let lock_pool = lock_pool.clone();
            let observer_pool = observer_pool.clone();
            async move {
                let token = format!("made-up-slow-self-role-{label}");
                let discord = SlowSettlementDiscord::start(
                    lock_pool,
                    observer_pool,
                    token.clone(),
                    "PUT",
                    reply_at,
                    Some(release),
                    204,
                    "",
                )
                .await;
                let lane = PgSendAdmission::new(pool.clone(), &token).unwrap();
                let rest = ActionExecutor::with_admission(
                    token.clone(),
                    Some(discord.origin.clone()),
                    Arc::new(lane),
                )
                .unwrap();

                let started = discord.arm_call_start();
                let exchange = rest
                    .self_role_step(
                        &GUILD.to_string(),
                        "100000000000000002",
                        "100000000000000003",
                        true,
                        || async { Ok(true) },
                    )
                    .await
                    .unwrap();

                assert_eq!(exchange.result, Ok(()), "{label}: {exchange:?}");
                assert!(exchange.response_received, "{label}: {exchange:?}");
                assert_eq!(exchange.response_status, Some(204), "{label}");
                assert_eq!(
                    discord.writes(),
                    1,
                    "{label}: must send exactly one role PUT"
                );
                discord.assert_crossed_deadline(label, started);
                let released = discord.wait_lock_released().await;
                assert!(
                    released > started + MODERATION_TIMEOUT,
                    "{label}: row lock must remain held past 5 s deadline"
                );

                let follow_up_lane = PgSendAdmission::new(pool, &token).unwrap();
                let follow_up = ActionExecutor::with_admission(
                    token,
                    Some(discord.origin.clone()),
                    Arc::new(follow_up_lane),
                )
                .unwrap();
                let next = next_call(&follow_up).await;
                if expects_free {
                    assert!(
                        next.is_ok(),
                        "{label}: lane must be free after settlement: {next:?}"
                    );
                } else {
                    assert!(
                        refused(&next),
                        "{label}: failed settlement must keep lane held: {next:?}"
                    );
                }
            }
        };

        tokio::join!(kick_run, audit_run, self_role_run);
    }

    lock_pool.close().await;
    admission_pool.close().await;
    db.close().await.unwrap();
}

#[tokio::test]
async fn unconfirmed_kick_audit_mirror_and_self_role_still_timeout_and_hold_lane() {
    use two_bot_core::audit_mirror::{AuditMirror, MirrorError};
    use two_bot_discord::executor::self_roles::SelfRoleRestError;

    let db = database().await;
    let observer_pool = db.pool().clone();
    let lock_pool = db.independent_pool().await.unwrap();

    let kick_fut = async {
        let token = "made-up-timeout-kick".to_owned();
        let discord = SlowSettlementDiscord::start(
            lock_pool.clone(),
            observer_pool.clone(),
            token.clone(),
            "DELETE",
            Duration::from_secs(30),
            None,
            204,
            "",
        )
        .await;
        let lane = PgSendAdmission::new(db.pool().clone(), &token).unwrap();
        let rest = ActionExecutor::with_admission(
            token.clone(),
            Some(discord.origin.clone()),
            Arc::new(lane),
        )
        .unwrap();

        let result = rest
            .kick_paced_guarded(
                &GUILD.to_string(),
                "3333",
                "wire timeout",
                |attempt| async move {
                    if attempt.mutation_uncertain {
                        Err("stop_after_uncertain")
                    } else {
                        Ok(())
                    }
                },
            )
            .await;

        assert_eq!(result, Err("stop_after_uncertain"));
        assert_eq!(discord.writes(), 1, "wire timeout must not replay DELETE");

        let next_lane = PgSendAdmission::new(db.pool().clone(), &token).unwrap();
        let next_rest = ActionExecutor::with_admission(
            token,
            Some(discord.origin.clone()),
            Arc::new(next_lane),
        )
        .unwrap();
        let next = next_call(&next_rest).await;
        assert!(
            refused(&next),
            "uncertain kick timeout must keep lane occupied: {next:?}"
        );
    };

    let audit_fut = async {
        let token = "made-up-timeout-audit".to_owned();
        let discord = SlowSettlementDiscord::start(
            lock_pool.clone(),
            observer_pool.clone(),
            token.clone(),
            "POST",
            Duration::from_secs(30),
            None,
            200,
            r#"{"id":"700"}"#,
        )
        .await;
        let lane = PgSendAdmission::new(db.pool().clone(), &token).unwrap();
        let rest = ActionExecutor::with_admission(
            token.clone(),
            Some(discord.origin.clone()),
            Arc::new(lane),
        )
        .unwrap();

        let message_id = delivery_nonce(&discord.origin);
        let posted = rest
            .post_mirror_checked("600", "audit entry", &message_id, async {
                Ok::<(), std::convert::Infallible>(())
            })
            .await
            .unwrap();

        assert!(
            matches!(posted, Err(MirrorError::Uncertain(_))),
            "wire timeout must stay uncertain: {posted:?}"
        );
        assert_eq!(
            discord.writes(),
            1,
            "wire timeout must not replay audit POST"
        );

        let next_lane = PgSendAdmission::new(db.pool().clone(), &token).unwrap();
        let next_rest = ActionExecutor::with_admission(
            token,
            Some(discord.origin.clone()),
            Arc::new(next_lane),
        )
        .unwrap();
        let next = next_call(&next_rest).await;
        assert!(
            refused(&next),
            "uncertain audit timeout must keep lane occupied: {next:?}"
        );
    };

    let self_role_fut = async {
        let token = "made-up-timeout-self-role".to_owned();
        let discord = SlowSettlementDiscord::start(
            lock_pool.clone(),
            observer_pool.clone(),
            token.clone(),
            "PUT",
            Duration::from_secs(30),
            None,
            204,
            "",
        )
        .await;
        let lane = PgSendAdmission::new(db.pool().clone(), &token).unwrap();
        let rest = ActionExecutor::with_admission(
            token.clone(),
            Some(discord.origin.clone()),
            Arc::new(lane),
        )
        .unwrap();

        let exchange = rest
            .self_role_step(
                &GUILD.to_string(),
                "100000000000000002",
                "100000000000000003",
                true,
                || async { Ok(true) },
            )
            .await
            .unwrap();

        assert_eq!(exchange.result, Err(SelfRoleRestError::Ambiguous));
        assert!(!exchange.response_received);
        assert_eq!(exchange.response_status, None);
        assert_eq!(discord.writes(), 1, "wire timeout must not replay role PUT");

        let next_lane = PgSendAdmission::new(db.pool().clone(), &token).unwrap();
        let next_rest = ActionExecutor::with_admission(
            token,
            Some(discord.origin.clone()),
            Arc::new(next_lane),
        )
        .unwrap();
        let next = next_call(&next_rest).await;
        assert!(
            refused(&next),
            "uncertain self-role timeout must keep lane occupied: {next:?}"
        );
    };

    tokio::join!(kick_fut, audit_fut, self_role_fut);
    lock_pool.close().await;
    db.close().await.unwrap();
}
