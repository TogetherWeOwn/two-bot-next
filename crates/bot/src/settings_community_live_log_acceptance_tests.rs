//! Protected acceptance: per-key `setting_changed` lines for the live five.
//!
//! PROTECTED FILE: the paired Builder reclassifies
//! `TWO_COMMUNITY_SCORECARD`, `TWO_COMMUNITY_RECOMMENDATIONS`,
//! `TWO_COMMUNITY_CORRECTION_CYCLES`, `TWO_PRESENCE_PROBE` and
//! `TWO_INACTIVITY_DAYS` to hot-wired without editing this file. Return
//! necessary corrections to the Test Author; never edit.
//!
//! Contract under test: a live poll carrying stored rows for the five
//! emits exactly one `setting_changed` line per key (names only — values
//! stay on their own lines by the existing generic path) inside a
//! `settings_applied` swap, and never a `settings_restart_required`
//! line for them. Pure in-memory via `live_channel`; no database.
#![cfg(test)]

use std::sync::{Arc, Mutex as StdMutex};

/// Capture settings events on this thread while the guard lives.
/// `set_default` is thread-scoped; `#[test]` is current-thread.
#[derive(Clone, Default)]
#[allow(dead_code)]
struct Capture(Arc<StdMutex<String>>);

impl Capture {}

impl std::io::Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("capture lock")
            .push_str(&String::from_utf8_lossy(buf));
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
    type Writer = Capture;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}
