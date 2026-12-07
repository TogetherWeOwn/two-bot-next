#![cfg(test)]

use two_bot_core::member_moderation_store::WarningHistoryEntry;

use super::*;

const EARLIEST: &str = "0001-01-01T00:00:00Z";

fn entry(index: u8, time: &str, recorder_id: Option<u64>) -> WarningHistoryEntry {
    WarningHistoryEntry {
        reference: format!("W-{index:064x}"),
        recorded_at_utc: time.to_owned(),
        recorder_id,
    }
}

fn page(entries: Vec<WarningHistoryEntry>) -> WarningHistoryPage {
    WarningHistoryPage {
        entries,
        next: None,
    }
}

#[test]
fn refuses_noncanonical_targets() {
    let page = page(vec![entry(1, EARLIEST, None)]);
    for target in [
        "",
        "0",
        "01",
        "+1",
        "1 ",
        "18446744073709551616",
        "<@1>",
        "１",
    ] {
        assert_eq!(
            render_warning_history(target, &page),
            Err(WarningHistoryUnavailable)
        );
    }
}
