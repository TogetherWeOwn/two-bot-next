//! Essential gateway termination bounds HTTP/job cleanup; shutdown drains the writer.
use std::{
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use futures_util::StreamExt as _;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream},
    sync::{oneshot, watch, Notify, RwLock},
};

use crate::{gateway::GatewayState, server, supervise_gateway, supervise_gateway_bounded};

enum Termination {
    Error,
    #[allow(dead_code)]
    End,
    #[allow(dead_code)]
    Panic,
}

async fn stops_http(termination: Termination) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (sender, receiver) = oneshot::channel();
    let task = tokio::spawn(async move {
        receiver.await.unwrap();
        match termination {
            Termination::Error => Err(sqlx::Error::InvalidArgument("not for logs".into())),
            Termination::End => Ok(()),
            Termination::Panic => panic!("injected test task failure"),
        }
    });
    let state = Arc::new(RwLock::new(GatewayState::Armed));
    let http_state = server::SharedState::new(Arc::clone(&state), None);
    let (shutdown, stop) = watch::channel(false);
    let (cleanup_started, cleanup_observed) = oneshot::channel();
    let (finish_cleanup, cleanup_gate) = oneshot::channel();
    let http = async move {
        axum::serve(listener, server::router(http_state).into_make_service())
            .with_graceful_shutdown(async move {
                server::shutdown_requested(stop).await;
                cleanup_started.send(()).unwrap();
                cleanup_gate.await.unwrap();
            })
            .await
    };
    let mut service = tokio::spawn(supervise_gateway(task, http, Arc::clone(&state), shutdown));

    let mut socket = TcpStream::connect(addr).await.unwrap();
    socket
        .write_all(b"GET /health HTTP/1.0\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), socket.read_to_end(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert!(response.starts_with(b"HTTP/1.0 200"));
    sender.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), cleanup_observed)
        .await
        .expect("gateway completion must request HTTP cleanup")
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(25), &mut service)
            .await
            .is_err(),
        "gateway failure must wait for gated HTTP cleanup"
    );
    finish_cleanup.send(()).unwrap();
    let error = tokio::time::timeout(Duration::from_secs(2), service)
        .await
        .unwrap()
        .unwrap()
        .expect_err("essential task termination must fail the service");
    assert_eq!(
        error.to_string(),
        "gateway task stopped; container restart required"
    );
    assert!(
        TcpStream::connect(addr).await.is_err(),
        "health listener must stop"
    );
}

#[tokio::test]
async fn gateway_error_stops_health_service() {
    stops_http(Termination::Error).await;
}

async fn shutdown_dispatch(stalled: bool, signal_before_http_finishes: bool) {
    let state = Arc::new(RwLock::new(GatewayState::Connected));
    let stop_state = Arc::clone(&state);
    let (shutdown, mut stopping) = watch::channel(false);
    let (release, wait) = std::sync::mpsc::channel();
    let (started, start) = oneshot::channel();
    let (queued, accepted) = oneshot::channel();
    let (stopped, stop) = oneshot::channel();
    let rows = Arc::new(std::sync::Mutex::new(Vec::new()));
    let observed = Arc::clone(&rows);
    let stream = futures_util::stream::iter([0, 1])
        .chain(futures_util::stream::once(async move {
            queued.send(()).unwrap();
            std::future::pending::<i32>().await
        }))
        .take_until(async move {
            stopping.wait_for(|stopping| *stopping).await.unwrap();
        });
    let mut started = Some(started);
    let task = tokio::spawn(async move {
        crate::dispatch::dispatch_bounded(
            stream,
            8,
            move |n, _| {
                if n == 0 {
                    started.take().unwrap().send(()).unwrap();
                    // No handler-side timer: fatal supervision must finish
                    // before this fixture releases a permanently stalled writer.
                    wait.recv().unwrap();
                }
                observed.lock().unwrap().push(n);
            },
            || async move {
                *stop_state.write().await = GatewayState::Draining;
                stopped.send(()).unwrap();
            },
            if stalled {
                Duration::from_millis(80)
            } else {
                Duration::from_secs(2)
            },
            Duration::from_secs(2),
        )
        .await
        .map_err(|reason| sqlx::Error::InvalidArgument(reason.into()))
    });
    start.await.unwrap();
    accepted.await.unwrap();
    let mut service = tokio::spawn(supervise_gateway_bounded(
        task,
        async move {
            if signal_before_http_finishes {
                std::future::pending().await
            } else {
                Ok(())
            }
        },
        Arc::clone(&state),
        shutdown.clone(),
        Duration::from_secs(1),
    ));
    if signal_before_http_finishes {
        shutdown.send_replace(true);
    }
    tokio::time::timeout(Duration::from_secs(1), stop)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(*state.read().await, GatewayState::Draining);
    assert!(
        !service.is_finished(),
        "shutdown must not detach the writer"
    );
    if !stalled {
        release.send(()).unwrap();
    }
    let result = tokio::time::timeout(Duration::from_secs(2), &mut service).await;
    if stalled {
        // Always release before asserting so failures cannot hang test shutdown.
        release.send(()).unwrap();
    }
    let result = result.unwrap().unwrap();
    if stalled {
        assert!(result.is_err(), "deadline must force the process-exit path");
    } else {
        result.unwrap();
        assert_eq!(*rows.lock().unwrap(), vec![0, 1]);
    }
    assert_eq!(*state.read().await, GatewayState::Draining);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_completion_waits_for_accepted_dispatches_and_keeps_unready() {
    shutdown_dispatch(false, false).await;
}

struct Dropped(Arc<AtomicBool>);
impl Drop for Dropped {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn http_shutdown_signals_gateway_and_joins_graceful_cleanup() {
    let (shutdown, receiver) = watch::channel(false);
    let cleaned = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&cleaned);
    let task = tokio::spawn(async move {
        server::shutdown_requested(receiver).await;
        flag.store(true, Ordering::SeqCst);
        Ok(())
    });
    supervise_gateway(
        task,
        async { Ok(()) },
        Arc::new(RwLock::new(GatewayState::Armed)),
        shutdown,
    )
    .await
    .unwrap();
    assert!(cleaned.load(Ordering::SeqCst));
}

#[tokio::test]
async fn requested_gateway_stop_is_not_reported_as_a_restart_failure() {
    let (shutdown, _) = watch::channel(true);
    let task = tokio::spawn(async { Ok(()) });
    while !task.is_finished() {
        tokio::task::yield_now().await;
    }
    supervise_gateway(
        task,
        async { Ok(()) },
        Arc::new(RwLock::new(GatewayState::Armed)),
        shutdown,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn completed_gateway_requests_sticky_stop_before_first_http_poll() {
    let task = tokio::spawn(async { Ok(()) });
    while !task.is_finished() {
        tokio::task::yield_now().await;
    }
    // No receiver exists when supervise_gateway publishes cancellation.
    let (shutdown, receiver) = watch::channel(false);
    drop(receiver);
    let http_shutdown = shutdown.clone();
    let http = async move {
        assert!(*http_shutdown.borrow(), "stop must precede first HTTP poll");
        server::shutdown_requested(http_shutdown.subscribe()).await;
        Ok(())
    };
    let error = tokio::time::timeout(
        Duration::from_secs(2),
        supervise_gateway(
            task,
            http,
            Arc::new(RwLock::new(GatewayState::Armed)),
            shutdown,
        ),
    )
    .await
    .expect("late subscriber must observe the sticky stop")
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "gateway task stopped; container restart required"
    );
}

#[tokio::test]
async fn closed_stop_channel_requests_shutdown() {
    let (shutdown, receiver) = watch::channel(false);
    drop(shutdown);
    tokio::time::timeout(Duration::from_secs(2), server::shutdown_requested(receiver))
        .await
        .expect("closed stop channel must not wait for an OS signal");
}

#[tokio::test(start_paused = true)]
async fn stopped_http_drain_has_a_deadline() {
    let (shutdown, _) = watch::channel(false);
    let (started, started_rx) = oneshot::channel();
    let http = async move {
        started.send(()).unwrap();
        std::future::pending().await
    };
    let service = tokio::spawn(crate::website_jobs::serve_jobs(
        vec![],
        crate::jobs::statuses(&[], true),
        shutdown.clone(),
        http,
    ));
    started_rx.await.unwrap();
    shutdown.send_replace(true);
    let stopped_at = tokio::time::Instant::now();
    let error = tokio::time::timeout(
        crate::website_jobs::HTTP_DRAIN_TIMEOUT + Duration::from_secs(1),
        service,
    )
    .await
    .expect("HTTP draining must not wait forever")
    .unwrap()
    .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    assert_eq!(error.to_string(), "HTTP shutdown drain timed out");
    assert!(stopped_at.elapsed() >= crate::website_jobs::HTTP_DRAIN_TIMEOUT);
}

#[tokio::test(start_paused = true)]
async fn stalled_http_drain_does_not_bypass_website_job_join() {
    let dropped = Arc::new(AtomicBool::new(false));
    let http_dropped = Arc::new(AtomicBool::new(false));
    let starts = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(Notify::new());
    let job = crate::jobs::Job {
        name: "pending",
        cadence: Duration::from_secs(1),
        cadence_source: None,
        startup_jitter: Duration::ZERO,
        timeout: Duration::from_secs(300),
        action: Arc::new({
            let dropped = dropped.clone();
            let starts = starts.clone();
            let started = started.clone();
            move || {
                let guard = Dropped(dropped.clone());
                let starts = starts.clone();
                let started = started.clone();
                Box::pin(async move {
                    let _guard = guard;
                    starts.fetch_add(1, Ordering::SeqCst);
                    started.notify_one();
                    std::future::pending().await
                })
            }
        }),
    };
    let status = crate::jobs::statuses(&["pending"], false);
    let (shutdown, _) = watch::channel(false);
    let (fail, fail_rx) = oneshot::channel();
    let task = tokio::spawn(async move {
        fail_rx.await.unwrap();
        Err(sqlx::Error::InvalidArgument("not for logs".into()))
    });
    let http_guard = Dropped(http_dropped.clone());
    let http =
        crate::website_jobs::serve_jobs(vec![job], status.clone(), shutdown.clone(), async move {
            let _guard = http_guard;
            std::future::pending().await
        });
    let mut service = tokio::spawn(supervise_gateway(
        task,
        http,
        Arc::new(RwLock::new(GatewayState::Armed)),
        shutdown,
    ));
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("production job supervisor must start the pending action");
    // The deadline is for draining after stop, not the HTTP service's lifetime.
    tokio::time::advance(crate::website_jobs::HTTP_DRAIN_TIMEOUT * 2).await;
    tokio::task::yield_now().await;
    assert!(!http_dropped.load(Ordering::SeqCst));
    assert!(!service.is_finished());
    let status_gate = status.write().await;
    fail.send(()).unwrap();
    assert!(
        tokio::time::timeout(
            crate::website_jobs::HTTP_DRAIN_TIMEOUT + Duration::from_millis(25),
            &mut service,
        )
        .await
        .is_err(),
        "HTTP deadline must not bypass the job supervisor's gated cleanup"
    );
    assert!(http_dropped.load(Ordering::SeqCst), "HTTP drain is bounded");
    assert!(
        dropped.load(Ordering::SeqCst),
        "job action must be cancelled"
    );
    drop(status_gate);
    let error = tokio::time::timeout(Duration::from_secs(1), service)
        .await
        .expect("restart must finish once independent job cleanup completes")
        .unwrap()
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "gateway task stopped; container restart required"
    );
    assert!(!status.read().await["pending"].running);
    tokio::time::advance(Duration::from_secs(60)).await;
    tokio::task::yield_now().await;
    assert_eq!(starts.load(Ordering::SeqCst), 1, "no later website ticks");
}

// TOG-13044: the failing class stays readable on /readyz for a bounded linger.

async fn readyz_body(state: &server::SharedState) -> serde_json::Value {
    use tower::ServiceExt as _;
    let response = server::router(state.clone())
        .oneshot(
            axum::http::Request::builder()
                .uri("/readyz")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    );
    let bytes = axum::body::to_bytes(response.into_body(), 8192)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test(start_paused = true)]
async fn shutdown_cuts_the_failure_linger_short() {
    use crate::gateway_failure::FailureClass;
    let state = server::SharedState::new(Arc::new(RwLock::new(GatewayState::Armed)), None);
    let (shutdown, stopping) = watch::channel(false);
    let publish = tokio::spawn({
        let state = state.clone();
        async move {
            let failed = crate::gateway_failure::step_failure(
                FailureClass::GatewayRuntimeFailed,
                "gateway_run",
                sqlx::Error::InvalidArgument("lifecycle test".into()),
            );
            crate::publish_gateway_failure(
                &state.gateway,
                &state.failure,
                &failed,
                stopping,
                Duration::from_secs(3600),
            )
            .await;
        }
    });
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!publish.is_finished());
    shutdown.send_replace(true);
    tokio::time::timeout(Duration::from_secs(1), publish)
        .await
        .expect("a stop request must not wait out the linger")
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_already_draining_gateway_is_not_reverted_to_starting() {
    use crate::gateway_failure::FailureClass;
    let state = server::SharedState::new(Arc::new(RwLock::new(GatewayState::Draining)), None);
    let (_shutdown, stopping) = watch::channel(false);
    let failed = crate::gateway_failure::step_failure(
        FailureClass::GatewayRuntimeFailed,
        "gateway_run",
        sqlx::Error::InvalidArgument("lifecycle test".into()),
    );
    crate::publish_gateway_failure(
        &state.gateway,
        &state.failure,
        &failed,
        stopping,
        Duration::ZERO,
    )
    .await;
    assert_eq!(*state.gateway.read().await, GatewayState::Draining);
    assert!(readyz_body(&state).await.get("gateway_failure").is_some());
}

#[tokio::test(start_paused = true)]
async fn supervisor_still_exits_with_an_error_after_a_lingering_failure() {
    use crate::gateway_failure::FailureClass;
    let state = server::SharedState::new(Arc::new(RwLock::new(GatewayState::Armed)), None);
    let (shutdown, stopping) = watch::channel(false);
    let task = tokio::spawn({
        let state = state.clone();
        async move {
            let failed = crate::gateway_failure::step_failure(
                FailureClass::AutomodConfigInvalid,
                "automod_config",
                sqlx::Error::InvalidArgument("lifecycle test".into()),
            );
            crate::publish_gateway_failure(
                &state.gateway,
                &state.failure,
                &failed,
                stopping,
                Duration::from_secs(15),
            )
            .await;
            Err(sqlx::Error::InvalidArgument("not for logs".into()))
        }
    });
    // HTTP stays up until the supervisor signals the drain, like the real server.
    let http_stop = shutdown.subscribe();
    let service = tokio::spawn(supervise_gateway_bounded(
        task,
        async move {
            server::shutdown_requested(http_stop).await;
            Ok(())
        },
        Arc::clone(&state.gateway),
        shutdown,
        Duration::from_secs(35),
    ));
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert!(
        !service.is_finished(),
        "HTTP must outlive the failure for the linger"
    );
    assert_eq!(
        readyz_body(&state).await["gateway_failure"]["class"],
        "automod_config_invalid"
    );
    let result = tokio::time::timeout(Duration::from_secs(10), service)
        .await
        .expect("supervisor exits once the linger ends")
        .unwrap();
    assert!(result.is_err(), "the process must still exit nonzero");
    assert_eq!(*state.gateway.read().await, GatewayState::Draining);
}

#[tokio::test]
async fn serve_jobs_fails_fast_on_an_unregistered_name() {
    let job = crate::jobs::Job {
        name: "ghost",
        cadence: Duration::from_secs(1),
        cadence_source: None,
        startup_jitter: Duration::ZERO,
        timeout: Duration::from_secs(30),
        action: Arc::new(|| Box::pin(async { Ok(()) })),
    };
    let status = crate::jobs::statuses(&["good"], false);
    let (shutdown, stopping) = watch::channel(false);
    // Never-resolving HTTP: the registration check must fire before any drain.
    let http = std::future::pending::<std::io::Result<()>>();
    let error = tokio::time::timeout(
        Duration::from_secs(5),
        crate::website_jobs::serve_jobs(vec![job], status, shutdown, http),
    )
    .await
    .expect("registration fails fast, without draining HTTP")
    .expect_err("an unregistered name fails at spawn");
    assert_eq!(error.to_string(), "unregistered job: ghost");
    assert!(
        *stopping.borrow(),
        "registration failure must latch shutdown before returning to the reconcile owner"
    );
}
