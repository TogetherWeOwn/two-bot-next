//! One ordered blocking worker behind a bounded queue. Reception runs apart
//! from dispatch I/O until the queue is full, then stops reading until a slot
//! frees.

use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc,
};
use std::time::Duration;

use futures_util::{Stream, StreamExt};
use tokio::sync::{mpsc, watch};

pub const DISPATCH_BACKLOG: usize = 64;
pub const DISPATCH_IO_MAX: Duration = Duration::from_secs(20);
pub const DISPATCH_DRAIN_MAX: Duration = Duration::from_secs(30);
const BACKLOG_LOG_EVERY: Duration = Duration::from_secs(60);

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
    waiting: Arc<AtomicUsize>,
    barrier: Option<T>,
    progress: watch::Sender<Option<tokio::time::Instant>>,
    cancelled: Arc<AtomicBool>,
    io_max: Duration,
}

impl<T> DispatchWorker<T> {
    pub fn renew_deadline(&self) -> bool {
        if self.cancelled.load(Ordering::Acquire) {
            return false;
        }
        self.progress
            .send_replace(Some(tokio::time::Instant::now() + self.io_max));
        true
    }

    pub fn next_if(&mut self, compatible: impl FnOnce(&T) -> bool) -> Option<T> {
        let queued = self.rx.try_recv().ok()?;
        self.waiting.fetch_sub(1, Ordering::AcqRel);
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

    /// Tells at any later moment, also while work is applied, whether events wait.
    pub fn events_wait(&self) -> impl Fn() -> bool + Send + Sync + 'static {
        let waiting = Arc::clone(&self.waiting);
        move || waiting.load(Ordering::Acquire) > 0
    }
}

/// Counts every pause and logs at most one a minute.
#[derive(Default)]
struct BacklogLog {
    paused_at: Option<tokio::time::Instant>,
    logged_at: Option<tokio::time::Instant>,
}

impl BacklogLog {
    fn full(&mut self) {
        self.paused_at = Some(tokio::time::Instant::now());
        two_bot_core::metrics::global().gateway_dispatch_wait();
    }

    fn freed(&mut self, capacity: usize) {
        let Some(waited) = self.paused_at.take().map(|at| at.elapsed()) else {
            return;
        };
        if self
            .logged_at
            .is_some_and(|at| at.elapsed() < BACKLOG_LOG_EVERY)
        {
            return;
        }
        self.logged_at = Some(tokio::time::Instant::now());
        tracing::warn!(
            msg = "gateway_backlog_full",
            capacity,
            waited_ms = u64::try_from(waited.as_millis()).unwrap_or(u64::MAX),
            "gateway dispatch queue filled; reading paused until a slot freed (sampled; see two_bot_gateway_dispatch_waits_total)"
        );
    }
}

/// A full queue pauses `stream` and holds the event that did not fit. Order is
/// kept, but unread events depend on the connection or an accepted RESUME.
///
/// `io_max` does not bound the pause: a handler can renew its deadline before a
/// slot frees. A paused stream sends no heartbeat, so one can go out late even
/// when the pause is shorter than the heartbeat interval.
///
/// Stop reception/readiness before the drain. `io_max` limits the time between
/// deadline renewals and `drain_max` limits the entire drain.
/// Timeout is fatal: spawn_blocking cannot cancel running code. The essential
/// task supervisor MUST exit the process, not await runtime shutdown or reconnect
/// alongside an old writer. Uncommitted dispatches replay from the durable
/// checkpoint only if Discord accepts RESUME. That replay can repeat an action
/// that ran before its checkpoint was saved.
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
    let waiting = Arc::new(AtomicUsize::new(0));
    let mut dispatcher = DispatchWorker {
        rx,
        waiting: Arc::clone(&waiting),
        barrier: None,
        progress,
        cancelled: Arc::clone(&cancelled),
        io_max,
    };
    let mut worker = tokio::task::spawn_blocking(move || {
        while let Some(event) = dispatcher.barrier.take().or_else(|| {
            let event = dispatcher.rx.blocking_recv()?;
            dispatcher.waiting.fetch_sub(1, Ordering::AcqRel);
            Some(event)
        }) {
            if !dispatcher.renew_deadline() {
                break;
            }
            handle(event, &mut dispatcher);
            dispatcher.progress.send_replace(None);
        }
    });
    futures_util::pin_mut!(stream);
    let mut held = None;
    let mut backlog = BacklogLog::default();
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
            slot = tx.reserve(), if held.is_some() => {
                let (Ok(slot), Some(event)) = (slot, held.take()) else {
                    break Err("dispatch worker unavailable");
                };
                slot.send(event);
                backlog.freed(capacity);
            }
            item = stream.next(), if held.is_none() => {
                let Some(event) = item else { break Ok(()) };
                waiting.fetch_add(1, Ordering::AcqRel);
                match tx.try_send(event) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(event)) => {
                        held = Some(event);
                        backlog.full();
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
    use std::sync::{mpsc::TryRecvError, Arc};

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
    async fn the_worker_sees_events_that_come_while_it_works() {
        let (send, receive) = mpsc::unbounded_channel();
        let stream = futures_util::stream::unfold(receive, |mut receive| async move {
            receive.recv().await.map(|event| (event, receive))
        });
        let (seen, mut sees) = mpsc::unbounded_channel();
        let (release, wait) = std::sync::mpsc::channel();
        let mut next = async || {
            tokio::time::timeout(Duration::from_secs(5), sees.recv())
                .await
                .expect("the worker sees the next change")
        };
        let worker = tokio::spawn(dispatch_bounded(
            stream,
            8,
            move |event, worker| {
                let events_wait = worker.events_wait();
                let works_on = |event| {
                    let mut before = None;
                    while matches!(wait.try_recv(), Err(TryRecvError::Empty)) {
                        let now = events_wait();
                        if before.replace(now) != Some(now) {
                            seen.send((event, now)).unwrap();
                        }
                        std::thread::sleep(Duration::from_millis(1));
                    }
                };
                works_on(event);
                if event == 2 {
                    works_on(worker.next_if(|_| true).unwrap());
                }
            },
            || async {},
            Duration::from_secs(20),
            Duration::from_secs(20),
        ));
        send.send(1).unwrap();
        assert_eq!(next().await, Some((1, false)));
        send.send(2).unwrap();
        send.send(3).unwrap();
        assert_eq!(next().await, Some((1, true)));
        drop(send);
        for change in [Some((2, true)), Some((3, false)), None] {
            release.send(()).unwrap();
            assert_eq!(next().await, change);
        }
        assert_eq!(worker.await.unwrap(), Ok(()));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stalled_writer_behind_a_full_queue_still_stops_and_runs_nothing_more() {
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let ran = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = Arc::clone(&ran);
        let stream = futures_util::stream::iter(1..=10).chain(futures_util::stream::pending());
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            dispatch_bounded(
                stream,
                2,
                move |event, _| {
                    seen.lock().unwrap().push(event);
                    let _ = wait.recv();
                },
                || async {},
                Duration::from_millis(40),
                Duration::from_secs(2),
            ),
        )
        .await
        .unwrap();
        assert_eq!(result, Err("dispatch I/O deadline exceeded"));
        drop(release);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            *ran.lock().unwrap(),
            [1],
            "queued events must stay unrun for the replay"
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
