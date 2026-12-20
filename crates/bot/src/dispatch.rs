//! One ordered blocking worker; reception must never wait for dispatch I/O.

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;

use futures_util::{Stream, StreamExt};
use tokio::sync::{mpsc, watch};

pub const DISPATCH_BACKLOG: usize = 64;
pub const DISPATCH_IO_MAX: Duration = Duration::from_secs(20);
pub const DISPATCH_DRAIN_MAX: Duration = Duration::from_secs(30);

#[cfg(test)]
pub async fn dispatch_ordered<T, S, F>(
    stream: S,
    capacity: usize,
    mut handle: F,
) -> Result<(), &'static str>
where
    T: Send + 'static,
    S: Stream<Item = T>,
    F: FnMut(T) + Send + 'static,
{
    dispatch_bounded(
        stream,
        capacity,
        move |event, _| handle(event),
        || async {},
        DISPATCH_IO_MAX,
        DISPATCH_DRAIN_MAX,
    )
    .await
}

pub struct DispatchWorker<T> {
    rx: mpsc::Receiver<T>,
    barrier: Option<T>,
    progress: watch::Sender<Option<tokio::time::Instant>>,
    last_published: std::cell::Cell<Option<tokio::time::Instant>>,
    cancelled: Arc<AtomicBool>,
    io_max: Duration,
}

impl<T> DispatchWorker<T> {
    pub fn renew_deadline(&self) -> bool {
        if self.cancelled.load(Ordering::Acquire) {
            return false;
        }
        let now = tokio::time::Instant::now();
        let min_refresh = (self.io_max / 4).min(Duration::from_secs(1));
        let should_publish = match self.last_published.get() {
            None => true,
            Some(previous) => now.saturating_duration_since(previous) >= min_refresh,
        };
        if should_publish {
            self.last_published.set(Some(now));
            self.progress.send_replace(Some(now + self.io_max));
        }
        true
    }

    fn clear_deadline(&self) {
        if self.last_published.take().is_some() {
            self.progress.send_replace(None);
        }
    }

    pub fn next_if(&mut self, compatible: impl FnOnce(&T) -> bool) -> Option<T> {
        let queued = self.rx.try_recv().ok()?;
        if compatible(&queued) {
            return Some(queued);
        }
        self.barrier = Some(queued);
        None
    }

    /// Snapshot how many followups can be considered before applying work.
    pub fn queued_len(&self) -> usize {
        self.rx.len()
    }
}

/// Stop reception/readiness before draining a retained overflow tail. Both an
/// individual handler and the entire drain (including tail enqueue) are bounded.
/// Timeout is fatal: spawn_blocking cannot cancel running code. The essential
/// task supervisor MUST exit the process, not await runtime shutdown or reconnect
/// alongside an old writer. A durable checkpoint replays uncommitted dispatches.
pub async fn dispatch_bounded<T, S, F, Stop, Stopped>(
    stream: S,
    capacity: usize,
    mut handle: F,
    on_stop: Stop,
    io_max: Duration,
    drain_max: Duration,
) -> Result<(), &'static str>
where
    T: Send + 'static,
    S: Stream<Item = T>,
    F: FnMut(T, &mut DispatchWorker<T>) + Send + 'static,
    Stop: FnOnce() -> Stopped,
    Stopped: std::future::Future<Output = ()>,
{
    let (tx, rx) = mpsc::channel(capacity);
    let (progress, mut deadline) = watch::channel(None);
    let cancelled = Arc::new(AtomicBool::new(false));
    let mut dispatcher = DispatchWorker {
        rx,
        barrier: None,
        progress,
        last_published: std::cell::Cell::new(None),
        cancelled: Arc::clone(&cancelled),
        io_max,
    };
    let mut worker = tokio::task::spawn_blocking(move || {
        while let Some(event) = dispatcher
            .barrier
            .take()
            .or_else(|| dispatcher.rx.blocking_recv())
        {
            if !dispatcher.renew_deadline() {
                break;
            }
            handle(event, &mut dispatcher);
            if dispatcher.barrier.is_none() && dispatcher.rx.is_empty() {
                dispatcher.clear_deadline();
            }
        }
    });
    futures_util::pin_mut!(stream);
    let mut tail = None;
    let result = loop {
        let active_deadline = *deadline.borrow_and_update();
        let stalled = async {
            match active_deadline {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            result = &mut worker => {
                on_stop().await;
                return match result {
                    Ok(()) => Err("dispatch worker ended unexpectedly"),
                    Err(_) => Err("dispatch worker failed"),
                };
            }
            _ = stalled => { break Err("dispatch I/O deadline exceeded"); }
            _ = deadline.changed() => {}
            item = stream.next() => {
                let Some(event) = item else { break Ok(()) };
                match tx.try_send(event) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(event)) => {
                        let wait_budget = (io_max / 4).min(Duration::from_millis(50));
                        let backpressure_deadline = tokio::time::Instant::now() + wait_budget;
                        let mut pending = Some(event);
                        let fail_reason = loop {
                            let active_deadline = *deadline.borrow_and_update();
                            let next_deadline = active_deadline
                                .map_or(backpressure_deadline, |at| at.min(backpressure_deadline));
                            tokio::select! {
                                biased;
                                result = &mut worker => {
                                    on_stop().await;
                                    return match result {
                                        Ok(()) => Err("dispatch worker ended unexpectedly"),
                                        Err(_) => Err("dispatch worker failed"),
                                    };
                                }
                                permit = tx.reserve() => {
                                    match permit {
                                        Ok(permit) => {
                                            if let Some(ev) = pending.take() {
                                                permit.send(ev);
                                            }
                                            break None;
                                        }
                                        Err(_) => break Some("dispatch worker unavailable"),
                                    }
                                }
                                _ = tokio::time::sleep_until(next_deadline) => {
                                    if active_deadline.is_some_and(|at| at <= backpressure_deadline) {
                                        break Some("dispatch I/O deadline exceeded");
                                    }
                                    break Some("dispatch backlog full");
                                }
                                _ = deadline.changed() => {}
                            }
                        };
                        if let Some(reason) = fail_reason {
                            tail = pending;
                            break Err(reason);
                        }
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        break Err("dispatch worker unavailable");
                    }
                }
            }
        }
    };
    on_stop().await;
    if result == Err("dispatch I/O deadline exceeded") {
        cancelled.store(true, Ordering::Release);
        return result;
    }
    let drain = async {
        if let Some(event) = tail {
            tx.send(event)
                .await
                .map_err(|_| "dispatch worker unavailable")?;
        }
        drop(tx);
        worker.await.map_err(|_| "dispatch worker failed")?;
        result
    };
    futures_util::pin_mut!(drain);
    let drain_deadline = tokio::time::Instant::now() + drain_max;
    loop {
        let active_deadline = *deadline.borrow_and_update();
        let next_deadline = active_deadline.map_or(drain_deadline, |at| at.min(drain_deadline));
        tokio::select! {
            biased;
            result = &mut drain => return result,
            _ = tokio::time::sleep_until(next_deadline) => {
                cancelled.store(true, Ordering::Release);
                return Err(if next_deadline == drain_deadline {
                    "dispatch drain deadline exceeded"
                } else {
                    "dispatch I/O deadline exceeded"
                });
            }
            _ = deadline.changed() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn never_completing_handler_exits_essential_supervisor_without_overflow() {
        let (release, wait) = std::sync::mpsc::channel();
        let (started, start) = tokio::sync::oneshot::channel();
        let (stopped, mut stop) = tokio::sync::oneshot::channel();
        let stream = futures_util::stream::once(async { 1 }).chain(futures_util::stream::pending());
        let mut started = Some(started);
        let worker = tokio::spawn(async move {
            dispatch_bounded(
                stream,
                8,
                move |_, _| {
                    started.take().unwrap().send(()).unwrap();
                    wait.recv().unwrap();
                },
                || async move {
                    stopped.send(()).unwrap();
                },
                Duration::from_millis(40),
                Duration::from_secs(2),
            )
            .await
            .map_err(|reason| sqlx::Error::InvalidArgument(reason.into()))
        });
        start.await.unwrap();
        let state = Arc::new(tokio::sync::RwLock::new(
            crate::gateway::GatewayState::Connected,
        ));
        let (shutdown, stopping) = watch::channel(false);
        let (http_stopped, mut http_stop) = tokio::sync::oneshot::channel();
        let http = async move {
            crate::server::shutdown_requested(stopping).await;
            http_stopped.send(()).unwrap();
            Ok(())
        };
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            crate::supervise_gateway(worker, http, Arc::clone(&state), shutdown),
        )
        .await;
        let stopped = stop.try_recv();
        let http_stopped = http_stop.try_recv();
        let final_state = *state.read().await;
        release.send(()).unwrap();
        assert!(stopped.is_ok(), "readiness stop must precede fatal return");
        assert!(
            http_stopped.is_ok(),
            "HTTP cleanup must observe shutdown before fatal return"
        );
        assert_eq!(final_state, crate::gateway::GatewayState::Draining);
        assert_eq!(
            result.unwrap().unwrap_err().to_string(),
            "gateway task stopped; container restart required",
            "supervisor must terminate without releasing the handler"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn worker_panic_is_fatal_even_when_no_more_events_arrive() {
        let stream = futures_util::stream::once(async { 1 }).chain(futures_util::stream::pending());
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            dispatch_ordered(stream, 1, |_| panic!("fixture failure")),
        )
        .await
        .unwrap();
        assert_eq!(result, Err("dispatch worker failed"));
    }
}
