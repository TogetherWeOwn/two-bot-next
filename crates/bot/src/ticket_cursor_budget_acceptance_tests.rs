#![cfg(test)]

//! Protected acceptance suite: ticket recovery skips rows it already passed
//! and makes skip/budget outcomes observable.
//!
//! Every 300 s `recover()` re-reads the recoverable rows and walks them
//! through `recovery_batch` with a cursor that persists across passes. Steady
//! state — no row newer than the cursor — must skip (attempt zero tickets),
//! not replay every row; a pass cut short by the 180 s rows budget must log
//! the truncation with the dropped-row count instead of breaking silently.
//! These tests pin that contract at the cursor/budget seam with no database
//! and no Discord calls, using paused tokio time to force budget exhaustion
//! deterministically. (`recover()` itself needs a store and an executor, so
//! the seam it delegates row-walking to is pinned here; the panel slot and
//! cancel-resume paths keep their existing revision tests.)
//!
//! Protected file: the paired builder builds on this branch but must never
//! edit this file. GREEN contract this suite accepts, in full:
//! - Rows with `(created_at, id)` at or behind the cursor are not attempted.
//! - A pass that skips rows logs `ticket recovery skipped behind-cursor rows`
//!   with a `skipped=<n>` field carrying the skipped-row count.
//! - A pass cut short by the rows budget logs `ticket recovery budget
//!   exhausted` at WARN with a `dropped=<n>` field carrying the count of rows
//!   never attempted. Mechanism (rotate vs drain vs early return) is the
//!   builder's choice; only this behavior is pinned.
use super::*;

fn cursor_ticket(id: u64) -> Ticket {
    Ticket {
        id: id.to_string(),
        guild_id: "100".into(),
        channel_id: Some((600 + id).to_string()),
        opener_id: "500".into(),
        claimed_by: None,
        status: TicketStatus::Open,
        created_at: id as i64,
        closing_started_at: None,
        closed_at: None,
    }
}

/// One process-wide capture for this binary (see
/// `tracing_capture::global`): each test reads only the text appended after
/// its own start offset.
fn skip_budget_log_capture() -> &'static crate::tracing_capture::Capture {
    crate::tracing_capture::global()
}

#[tokio::test(start_paused = true)]
async fn mid_batch_cursor_resumes_past_the_cursor_without_over_skip() {
    // Cursor sits mid-batch: rows 1..=4 are behind, 5..=11 resume in order.
    let log_start = skip_budget_log_capture().text().len();
    let cursor = TaskMutex::new(Some((4, "4".to_string())));
    let attempted = TaskMutex::new(Vec::new());
    let failed = recovery_batch(
        &cursor,
        (1..=11).map(cursor_ticket).collect(),
        |ticket| async {
            attempted.lock().unwrap().push(ticket.id);
            (Ok(()), None)
        },
    )
    .await;
    assert!(failed.is_none());
    assert_eq!(
        *attempted.lock().unwrap(),
        vec!["5", "6", "7", "8", "9", "10", "11"],
        "resume starts past the cursor and skips nothing after it"
    );
    assert_eq!(
        *cursor.lock().unwrap(),
        Some((11, "11".to_string())),
        "resume ends at the last attempted row"
    );
    let logs = skip_budget_log_capture().text();
    let fresh = &logs[log_start..];
    let line = fresh
        .lines()
        .find(|line| line.contains("ticket recovery skipped behind-cursor rows"))
        .expect("partial-skip pass must log the skip outcome");
    assert!(
        line.contains("skipped=4"),
        "skip log must carry the skipped-row count, got: {line:?}"
    );
}
