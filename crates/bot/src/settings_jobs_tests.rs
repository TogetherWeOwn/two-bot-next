use std::sync::Mutex as StdMutex;

use serde_json::json;
use two_bot_core::settings::{SettingRow, SettingsSnapshot};

use super::*;

// Protected acceptance wiring (TOG-36209; builder TOG-36216 must not edit
// this line or the module it loads): the /ops override merge pins live in a
// dedicated child module so the implementation cannot silently narrow them.
#[path = "ops_overrides_acceptance_tests.rs"]
mod ops_overrides_acceptance_tests;

fn row(guild: &str, key: &str, value: serde_json::Value) -> SettingRow {
    SettingRow {
        guild_id: guild.to_owned(),
        key: key.to_owned(),
        value,
        version: 1,
    }
}

/// Capture settings events on this thread while the guard lives. Unrelated
/// SQL/supervisor timings can contain numeric cold values by coincidence.
/// `set_default` is thread-scoped; `#[tokio::test]` is current-thread,
/// so supervised job tasks land in the buffer too.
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

#[test]
fn snapshot_validation_refuses_only_malformed_rows() {
    let valid = SettingsSnapshot {
        revision: 3,
        rows: vec![
            row("g1", "TWO_RAID_JOIN_THRESHOLD", json!(3)),
            row("g2", "TWO_RAID_JOIN_THRESHOLD", json!(9)),
        ],
    };
    assert!(validate_snapshot(&valid).is_ok());
    for (guild, key) in [("", "K"), ("g1", "")] {
        let bad = SettingsSnapshot {
            revision: 4,
            rows: vec![row(guild, key, json!(1))],
        };
        assert_eq!(
            validate_snapshot(&bad),
            Err("empty guild_id or key"),
            "{guild}/{key}"
        );
    }
    let duplicate = SettingsSnapshot {
        revision: 4,
        rows: vec![row("g1", "K", json!(1)), row("g1", "K", json!(2))],
    };
    assert_eq!(
        validate_snapshot(&duplicate),
        Err("duplicate guild_id/key pair")
    );
}
