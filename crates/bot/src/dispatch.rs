//! One ordered blocking worker behind a bounded queue. Reception runs apart
//! from dispatch I/O until the queue is full, then stops reading until a slot
//! frees. Around the new session of a cold resume it reads ahead, up to a limit.

use std::collections::VecDeque;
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
/// How many events more than the queue takes reception may hold while it reads
/// ahead. They keep their order and wait for the same worker.
pub const DISPATCH_READ_AHEAD: usize = 1024;
/// How long a stop may take to queue those. The rest replays, like any event
/// that was not saved.
const READ_AHEAD_DRAIN_MAX: Duration = Duration::from_secs(5);
const BACKLOG_LOG_EVERY: Duration = Duration::from_secs(60);

#[cfg(test)]
pub async fn dispatch_bounded<T, S, F, Stop, Stopped>(
    stream: S,
    capacity: usize,
    handle: F,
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
    let never = ReadAhead::default();
    dispatch_reading_ahead(stream, capacity, handle, on_stop, io_max, drain_max, never).await
}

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

/// Lets [`dispatch_reading_ahead`] read past a full queue for as long as a
/// [`ReadingAhead`] exists, and after that until the worker has caught up.
#[derive(Clone, Default)]
pub struct ReadAhead {
    readers: Arc<AtomicUsize>,
    held: Arc<watch::Sender<Held>>,
}

/// How many events ever had to wait for room in the queue, and got it.
#[derive(Clone, Copy, Default)]
struct Held {
    joined: u64,
    left: u64,
}

impl ReadAhead {
    pub fn start(&self) -> ReadingAhead {
        self.readers.fetch_add(1, Ordering::AcqRel);
        ReadingAhead(self.clone())
    }

    fn active(&self) -> bool {
        self.readers.load(Ordering::Acquire) > 0
    }

    /// For the event that reception is reading now: resolves once it would also
    /// have been read without reading ahead. `None`: it would be read now.
    pub fn turn(&self) -> Option<impl std::future::Future<Output = ()> + Send + 'static> {
        let mut held = self.held.subscribe();
        let Held { joined, left } = *held.borrow_and_update();
        (left < joined).then_some(async move {
            if held.wait_for(|held| held.left >= joined).await.is_err() {
                std::future::pending::<()>().await;
            }
        })
    }
}

pub struct ReadingAhead(ReadAhead);

impl Drop for ReadingAhead {
    fn drop(&mut self) {
        self.0.readers.fetch_sub(1, Ordering::AcqRel);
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
        if self.paused_at.is_some() {
            return;
        }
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
///
/// While `read_ahead` is active, a full queue does not pause `stream` until
/// [`DISPATCH_READ_AHEAD`] events are held as well.
pub async fn dispatch_reading_ahead<T, S, F, Stop, Stopped>(
    stream: S,
    capacity: usize,
    mut handle: F,
    on_stop: Stop,
    io_max: Duration,
    drain_max: Duration,
    read_ahead: ReadAhead,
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
            dispatcher.progress.send_replace(None);
        }
    });
    futures_util::pin_mut!(stream);
    let mut held = VecDeque::new();
    let mut ahead = false;
    let mut backlog = BacklogLog::default();
    let result = loop {
        // Once ahead, stay ahead until the worker has caught up, or presses would
        // still wait for what piled up in the meantime.
        let behind = !held.is_empty() || tx.capacity() < tx.max_capacity();
        ahead = read_ahead.active() || (ahead && behind);
        let room = if ahead { DISPATCH_READ_AHEAD } else { 1 };
        if held.len() < room {
            backlog.freed(capacity);
        } else {
            backlog.full();
        }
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
            slot = tx.reserve(), if !held.is_empty() => {
                let (Ok(slot), Some(event)) = (slot, held.pop_front()) else {
                    break Err("dispatch worker unavailable");
                };
                slot.send(event);
                read_ahead.held.send_modify(|held| held.left += 1);
            }
            item = stream.next(), if held.len() < room => {
                let Some(event) = item else { break Ok(()) };
                let event = if held.is_empty() {
                    tx.try_send(event)
                } else {
                    Err(mpsc::error::TrySendError::Full(event))
                };
                match event {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(event)) => {
                        held.push_back(event);
                        read_ahead.held.send_modify(|held| held.joined += 1);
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
        // Presses among these are acknowledged, so a stop finishes what it can.
        if ahead {
            let _ = tokio::time::timeout(READ_AHEAD_DRAIN_MAX, async {
                for event in held {
                    if tx.send(event).await.is_err() {
                        break;
                    }
                    read_ahead.held.send_modify(|held| held.left += 1);
                }
            })
            .await;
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

    struct Stuck {
        read: Arc<AtomicUsize>,
        ran: Arc<std::sync::Mutex<Vec<usize>>>,
        release: std::sync::mpsc::Sender<()>,
        stop: tokio::sync::oneshot::Sender<()>,
        task: tokio::task::JoinHandle<Result<(), &'static str>>,
    }

    /// `sent` events, all read ahead of a worker that stands still until `release`.
    fn stuck_worker(sent: usize, read_ahead: ReadAhead) -> Stuck {
        let read = Arc::new(AtomicUsize::new(0));
        let ran = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let (reads, runs) = (Arc::clone(&read), Arc::clone(&ran));
        let stream = futures_util::stream::iter(0..sent)
            .inspect(move |_| {
                reads.fetch_add(1, Ordering::AcqRel);
            })
            .chain(futures_util::stream::pending())
            .take_until(stopped);
        let task = tokio::spawn(dispatch_reading_ahead(
            stream,
            2,
            move |event, _| {
                if event == 0 {
                    let _ = wait.recv();
                }
                runs.lock().unwrap().push(event);
            },
            || async {},
            DISPATCH_IO_MAX,
            DISPATCH_DRAIN_MAX,
            read_ahead,
        ));
        Stuck {
            read,
            ran,
            release,
            stop,
            task,
        }
    }

    async fn reads_exactly(read: &AtomicUsize, expected: usize) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while read.load(Ordering::Acquire) < expected {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the events are read");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(read.load(Ordering::Acquire), expected);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reading_ahead_is_bounded_and_keeps_every_event_in_order() {
        let read_ahead = ReadAhead::default();
        let reading = read_ahead.start();
        let sent = 2 * DISPATCH_READ_AHEAD;
        let Stuck {
            read,
            ran,
            release,
            stop,
            task,
        } = stuck_worker(sent, read_ahead);
        // One runs, two are queued, and the rest is held, also without the token.
        reads_exactly(&read, 3 + DISPATCH_READ_AHEAD).await;
        drop(reading);
        release.send(()).unwrap();
        reads_exactly(&read, sent).await;
        stop.send(()).unwrap();
        assert_eq!(task.await.unwrap(), Ok(()));
        assert_eq!(*ran.lock().unwrap(), (0..sent).collect::<Vec<_>>());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_event_read_early_has_its_turn_once_those_before_it_are_queued() {
        let read_ahead = ReadAhead::default();
        let _reading = read_ahead.start();
        assert!(read_ahead.turn().is_none(), "nothing is held");
        let stuck = stuck_worker(10, read_ahead.clone());
        reads_exactly(&stuck.read, 10).await;
        let mut turn = Box::pin(read_ahead.turn().expect("others are held"));
        assert!(futures_util::poll!(&mut turn).is_pending());
        stuck.release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), turn)
            .await
            .expect("those before it are queued");
        assert!(read_ahead.turn().is_none());
        stuck.stop.send(()).unwrap();
        assert_eq!(stuck.task.await.unwrap(), Ok(()));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn without_reading_ahead_a_full_queue_holds_one_event() {
        let Stuck {
            read,
            release,
            stop,
            task,
            ..
        } = stuck_worker(100, ReadAhead::default());
        reads_exactly(&read, 4).await;
        stop.send(()).unwrap();
        release.send(()).unwrap();
        assert_eq!(task.await.unwrap(), Ok(()));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stop_finishes_what_was_read_ahead() {
        let read_ahead = ReadAhead::default();
        let _reading = read_ahead.start();
        let Stuck {
            read,
            ran,
            release,
            stop,
            task,
        } = stuck_worker(100, read_ahead);
        reads_exactly(&read, 100).await;
        stop.send(()).unwrap();
        release.send(()).unwrap();
        assert_eq!(task.await.unwrap(), Ok(()));
        assert_eq!(*ran.lock().unwrap(), (0..100).collect::<Vec<_>>());
    }
}
