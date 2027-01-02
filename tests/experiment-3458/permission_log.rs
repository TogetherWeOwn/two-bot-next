//! Refuses every restricted command while a log listener is on, and prints
//! what the bot logged.
//!
//! `controlled.sh` copies this file into `crates/core/examples` of both versions.
//! Ids are made up.

use std::io::Write;
use std::sync::{Arc, Mutex};
use two_bot_core::command_permissions::{CommandSurface, COMMAND_PERMISSIONS};
use two_bot_core::{InteractionRouter, RouterGates, SlashContext, SlashOutcome};

const GUILD: u64 = 1111;

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Sends every restricted command twice, with unknown permissions and with none.
/// `/stats` and `/mod-preflight` are left out: they exist only for real servers.
fn refuse() -> usize {
    let router = InteractionRouter::new(RouterGates {
        configured_guild: Some(GUILD),
        scorecard: true,
        automations: true,
        announcements: true,
        moderation: true,
        voice: false,
        voice_assistant: false,
        tickets: true,
        self_roles: true,
        onboarding_picker: true,
        session_picker: true,
    });
    let restricted = COMMAND_PERMISSIONS
        .iter()
        .filter(|row| row.surface == CommandSurface::BuiltinSlash && row.required_permissions != 0)
        .filter(|row| !matches!(row.command, "stats" | "mod-preflight"));
    let mut refused = 0;
    for row in restricted {
        for actor_permissions in [None, Some(0)] {
            let outcome = router.route_slash(&SlashContext {
                name: row.command,
                guild_id: Some(GUILD),
                actor_permissions,
                custom_row: Some(true),
            });
            assert!(
                matches!(outcome, SlashOutcome::Refuse { .. }),
                "{}",
                row.command
            );
            refused += 1;
        }
    }
    refused
}

fn main() {
    let log = Log::default();
    let writer = log.clone();
    let listener = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || writer.clone())
        .finish();
    let refused = tracing::subscriber::with_default(listener, refuse);
    let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    let logged = text
        .lines()
        .filter(|line| line.contains("command_permission_denied"));
    assert_eq!(logged.count(), refused);
    print!("{text}");
}
