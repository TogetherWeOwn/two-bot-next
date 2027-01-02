//! Run a subprocess with a wall-clock deadline while draining both stdio pipes
//! concurrently. Waiting for exit before reading deadlocks whenever output
//! exceeds the OS pipe buffer (which Linux shrinks under `fs.pipe-user-pages-soft`
//! pressure).

use std::io;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const POLL_INTERVAL: Duration = Duration::from_millis(10);
const DRAIN_GRACE: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub enum BoundedError {
    TimedOut,
    Io(io::Error),
}

struct PipeReader {
    rx: Receiver<io::Result<Vec<u8>>>,
    handle: JoinHandle<()>,
}

impl PipeReader {
    fn spawn<R: io::Read + Send + 'static>(mut pipe: R) -> io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::Builder::new().spawn(move || {
            let mut buf = Vec::new();
            let result = pipe.read_to_end(&mut buf).map(|_| buf);
            let _ = tx.send(result);
        })?;
        Ok(Self { rx, handle })
    }

    fn finish(self, deadline: Instant) -> io::Result<Vec<u8>> {
        let wait = deadline.saturating_duration_since(Instant::now());
        match self.rx.recv_timeout(wait) {
            Ok(result) => {
                let _ = self.handle.join();
                result
            }
            Err(mpsc::RecvTimeoutError::Timeout) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out draining child pipe after exit",
            )),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = self.handle.join();
                Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "pipe reader thread exited without reporting a result",
                ))
            }
        }
    }
}

fn kill_and_reap(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

pub fn run_bounded(command: &mut Command, timeout: Duration) -> Result<Output, BoundedError> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(BoundedError::Io)?;
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        kill_and_reap(&mut child);
        return Err(BoundedError::Io(io::Error::other(
            "child stdio pipes were not captured",
        )));
    };
    let stdout_reader = match PipeReader::spawn(stdout) {
        Ok(reader) => reader,
        Err(error) => {
            kill_and_reap(&mut child);
            return Err(BoundedError::Io(error));
        }
    };
    let stderr_reader = match PipeReader::spawn(stderr) {
        Ok(reader) => reader,
        Err(error) => {
            kill_and_reap(&mut child);
            drop(stdout_reader);
            return Err(BoundedError::Io(error));
        }
    };

    let deadline = Instant::now() + timeout;
    let status: ExitStatus = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    kill_and_reap(&mut child);
                    drop(stdout_reader);
                    drop(stderr_reader);
                    return Err(BoundedError::TimedOut);
                }
                std::thread::sleep(POLL_INTERVAL.min(remaining));
            }
            Err(error) => {
                kill_and_reap(&mut child);
                drop(stdout_reader);
                drop(stderr_reader);
                return Err(BoundedError::Io(error));
            }
        }
    };

    let drain_deadline = Instant::now() + DRAIN_GRACE;
    let stdout = stdout_reader
        .finish(drain_deadline)
        .map_err(BoundedError::Io)?;
    let stderr = stderr_reader
        .finish(drain_deadline)
        .map_err(BoundedError::Io)?;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}
