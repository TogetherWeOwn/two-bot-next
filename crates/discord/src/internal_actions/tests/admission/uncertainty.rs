#![cfg(test)]
use super::*;
use crate::LanePolicy;
use two_bot_core::backup::guild_config_api::GuildConfigDiscordApi;
use two_bot_core::send_admission::LaneOutcome;

async fn assert_unknown_fences_restart(db: &TestDatabase, mock: &MockDiscord) {
    let occupied: bool = sqlx::query_scalar("SELECT in_flight FROM public.discord_send_admission")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert!(
        occupied,
        "complete exchange is not proof of a certain mutation"
    );
    let second = db.independent_pool().await.unwrap();
    let gate = Arc::new(PgSendAdmission::new(second.clone(), &token()).unwrap());
    let restarted =
        ActionExecutor::with_admission(token(), Some(mock.origin.clone()), gate.clone()).unwrap();
    assert!(matches!(
        restarted
            .post_message(CHANNEL, "replacement", Some(2), LanePolicy::FailFast)
            .await,
        Err(DiscordError::Unavailable(_))
    ));
    let api_base = format!("{}/api/v10", mock.origin);
    let mut backup = GuildConfigDiscordApi::with_admission(
        Some(&api_base),
        None,
        token(),
        "fixture-app".to_owned(),
        "fixture-guild".to_owned(),
        gate.clone(),
    )
    .unwrap();
    assert!(backup
        .write("POST", "/guilds/111/roles", json!({"name": "fixture"}))
        .await
        .is_err());
    let announced = announcement_executor(mock, gate);
    assert_eq!(
        run_live(&announced, &announcement("independent intent")).await,
        ExecutionOutcome::NoEffect(Refusal::SendAdmissionBlocked)
    );
    assert_eq!(
        mock.count(),
        1,
        "no wire attempt before authorized reconciliation"
    );
    second.close().await;
}

#[tokio::test]
async fn admission_action_uncertain_status_and_invalid_receipts_keep_cross_pool_fence() {
    for (status, body) in [
        (500, r#"{"message":"uncertain"}"#),
        (408, r#"{"message":"uncertain"}"#),
        (409, r#"{"message":"uncertain"}"#),
        (425, r#"{"message":"uncertain"}"#),
        (302, r#"{"message":"uncertain"}"#),
        (202, r#"{"id":"123"}"#),
        (200, "not JSON"),
        (201, "{}"),
        (201, r#"{"id":"0"}"#),
        (201, r#"{"id":"not-an-id"}"#),
    ] {
        let db = database().await;
        let mock = MockDiscord::start(Reply::new(status, body)).await;
        {
            let gate = Arc::new(PgSendAdmission::new(db.pool().clone(), &token()).unwrap());
            let action =
                ActionExecutor::with_admission(token(), Some(mock.origin.clone()), gate).unwrap();
            assert!(matches!(
                action
                    .post_message(
                        CHANNEL,
                        "first sticky replacement",
                        Some(1),
                        LanePolicy::FailFast
                    )
                    .await,
                Err(DiscordError::Unavailable(_))
            ));
        }
        assert_unknown_fences_restart(&db, &mock).await;
        db.close().await.unwrap();
    }
}

#[tokio::test]
async fn admission_valid_mutation_receipts_release_for_other_transports() {
    let db = database().await;
    let mock = MockDiscord::start(Reply::success()).await;
    let gate = Arc::new(PgSendAdmission::new(db.pool().clone(), &token()).unwrap());
    let action =
        ActionExecutor::with_admission(token(), Some(mock.origin.clone()), gate.clone()).unwrap();
    assert_eq!(
        action
            .post_message(CHANNEL, "fixture", None, LanePolicy::FailFast)
            .await
            .unwrap(),
        MESSAGE
    );
    let api_base = format!("{}/api/v10", mock.origin);
    let mut backup = GuildConfigDiscordApi::with_admission(
        Some(&api_base),
        None,
        token(),
        "fixture-app".to_owned(),
        "fixture-guild".to_owned(),
        gate.clone(),
    )
    .unwrap();
    assert_eq!(
        backup
            .write("POST", "/guilds/111/roles", json!({"name": "fixture"}))
            .await
            .unwrap()
            .unwrap()["id"],
        MESSAGE
    );
    assert_eq!(backup.writes, 1);
    let announced = announcement_executor(&mock, gate);
    assert!(matches!(
        run_live(&announced, &announcement("fixture")).await,
        ExecutionOutcome::Posted(_)
    ));
    assert_eq!(mock.count(), 3);
    db.close().await.unwrap();
}

#[tokio::test]
async fn admission_read_only_complete_5xx_does_not_hold_mutation_lane() {
    let db = database().await;
    let mock = MockDiscord::start(Reply::new(500, "unavailable")).await;
    let gate = Arc::new(PgSendAdmission::new(db.pool().clone(), &token()).unwrap());
    let action =
        ActionExecutor::with_admission(token(), Some(mock.origin.clone()), gate.clone()).unwrap();
    let path = format!("/channels/{CHANNEL}");
    for _ in 0..2 {
        assert_eq!(action.get_json_once(&path).await.unwrap(), None);
    }
    let second = db.independent_pool().await.unwrap();
    let restarted = PgSendAdmission::new(second.clone(), &token()).unwrap();
    let permit = restarted
        .admit()
        .await
        .expect("read-only status has no uncertain mutation");
    permit.finish(LaneOutcome::Sent).await.unwrap();
    assert_eq!(
        mock.count(),
        2,
        "one wire attempt per read, without retries"
    );
    {
        let requests = mock.requests.lock().unwrap();
        for request in requests.iter() {
            assert_eq!(request.method, "GET");
            assert_eq!(request.path, format!("/api/v10/channels/{CHANNEL}"));
        }
    }
    second.close().await;
    db.close().await.unwrap();
}

#[tokio::test]
async fn admission_caller_authorization_cannot_bypass_another_tokens_held_lane() {
    let db = database().await;
    let mock = MockDiscord::start(Reply::success()).await;
    let token_a = token();
    let token_b = format!("{}-other", token_a);
    let gate_a = Arc::new(PgSendAdmission::new(db.pool().clone(), &token_a).unwrap());
    let gate_b = PgSendAdmission::new(db.pool().clone(), &token_b).unwrap();
    let held_b = gate_b.admit().await.unwrap();
    let transport = crate::executor::HyperTransport::with_admission(
        token_a.clone(),
        Some(mock.origin.clone()),
        gate_a.clone(),
    )
    .unwrap();
    let request =
        twilight_http::request::Request::builder(&twilight_http::routing::Route::CreateMessage {
            channel_id: CHANNEL.parse().unwrap(),
        })
        .headers(std::iter::once((
            hyper::header::AUTHORIZATION,
            hyper::header::HeaderValue::from_str(&format!("Bot {token_b}")).unwrap(),
        )))
        .body(br#"{"content":"fixture"}"#.to_vec())
        .build()
        .unwrap();
    assert_eq!(
        transport
            .send_mutation(&request, None, |_| crate::LaneVerdict::Unknown(()))
            .await
            .unwrap_err(),
        "caller-supplied authorization is forbidden"
    );
    assert_eq!(mock.count(), 0);
    gate_a
        .admit()
        .await
        .unwrap()
        .finish(LaneOutcome::Sent)
        .await
        .unwrap();
    assert!(matches!(gate_b.admit().await, Err(AdmissionError::Blocked)));
    let action =
        ActionExecutor::with_admission(token_a.clone(), Some(mock.origin.clone()), gate_a).unwrap();
    action
        .post_message(CHANNEL, "bound token", None, LanePolicy::FailFast)
        .await
        .unwrap();
    assert_eq!(
        mock.requests.lock().unwrap()[0].authorization.as_deref(),
        Some(format!("Bot {token_a}").as_str())
    );
    assert_eq!(mock.count(), 1);
    drop(held_b);
    db.close().await.unwrap();
}

#[derive(Debug)]
struct GatedClaim {
    inner: PgSendAdmission,
    granted: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

impl SendAdmission for GatedClaim {
    fn token_key(&self) -> &two_bot_core::send_admission::TokenKey {
        self.inner.token_key()
    }

    fn admit(&self) -> two_bot_core::send_admission::ClaimFuture<'_> {
        let inner = self.inner.clone();
        let granted = Arc::clone(&self.granted);
        let release = Arc::clone(&self.release);
        Box::pin(async move {
            let permit = inner.admit().await?;
            granted.notify_one();
            release.notified().await;
            Ok(permit)
        })
    }
}

#[tokio::test]
async fn admission_cancelled_pre_wire_releases_but_cancelled_post_wire_keeps_slot_held() {
    use tokio::io::AsyncReadExt;

    // Pre-wire cancellation during DB grant releases the exact slot immediately.
    let db = database().await;
    let mock = MockDiscord::start(Reply::success()).await;
    let gate = PgSendAdmission::new(db.pool().clone(), &token()).unwrap();
    let granted = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let gated = Arc::new(GatedClaim {
        inner: gate.clone(),
        granted: Arc::clone(&granted),
        release: Arc::clone(&release),
    });
    let transport =
        crate::executor::HyperTransport::with_admission(token(), Some(mock.origin.clone()), gated)
            .unwrap();
    let request =
        twilight_http::request::Request::builder(&twilight_http::routing::Route::CreateMessage {
            channel_id: CHANNEL.parse().unwrap(),
        })
        .body(br#"{"content":"fixture"}"#.to_vec())
        .build()
        .unwrap();
    {
        let mut send = std::pin::pin!(
            transport.send_mutation(&request, None, |_| { crate::LaneVerdict::Sent(()) })
        );
        tokio::select! {
            biased;
            () = granted.notified() => {}
            res = &mut send => panic!("send returned before grant gate: {res:?}"),
        }
        let occupied: bool =
            sqlx::query_scalar("SELECT in_flight FROM public.discord_send_admission")
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert!(occupied, "DB grant must already hold the slot");
    }
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(2), async {
        while sqlx::query_scalar::<_, bool>("SELECT in_flight FROM public.discord_send_admission")
            .fetch_one(db.pool())
            .await
            .unwrap()
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("pre-wire cancelled grant must release the slot immediately");
    assert_eq!(mock.count(), 0, "no request may leave the wire");
    gate.admit()
        .await
        .expect("next send must be admitted immediately")
        .finish(LaneOutcome::Sent)
        .await
        .unwrap();

    // Post-wire cancellation after request bytes leave MUST keep the slot held.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let received = Arc::new(tokio::sync::Notify::new());
    let received_tx = Arc::clone(&received);
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = [0_u8; 512];
        let _ = socket.read(&mut buf).await.unwrap();
        received_tx.notify_one();
        std::future::pending::<()>().await;
    });
    let post_transport = crate::executor::HyperTransport::with_admission(
        token(),
        Some(origin),
        Arc::new(gate.clone()),
    )
    .unwrap();
    {
        let mut send = std::pin::pin!(
            post_transport.send_mutation(&request, None, |_| { crate::LaneVerdict::Sent(()) })
        );
        tokio::select! {
            biased;
            () = received.notified() => {}
            res = &mut send => panic!("send returned before server read bytes: {res:?}"),
        }
    }
    server.abort();
    let occupied: bool = sqlx::query_scalar("SELECT in_flight FROM public.discord_send_admission")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert!(
        occupied,
        "post-wire cancelled mutation must keep the slot held"
    );
    assert!(matches!(gate.admit().await, Err(AdmissionError::Blocked)));
    db.close().await.unwrap();
}
