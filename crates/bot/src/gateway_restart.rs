//! Correlate a socket drop with a committed replay on the next deployment.

use sha2::{Digest, Sha256};
use twilight_gateway::Shard;
use two_bot_core::gateway_session::GatewaySession;

const DEPLOY_ID: &str = match option_env!("BOT_DEPLOY_ID") {
    Some(id) => id,
    None => "unknown",
};

#[derive(Default)]
pub(crate) struct RestartObserver {
    replay: Option<RestartReplay>,
    active_cursor: Option<(String, u64)>,
}

pub(crate) struct RestartReplay {
    offered_sequence: u64,
    replayed_events: u64,
    sequence_gaps: u64,
}

impl RestartReplay {
    pub(crate) fn committed(self, cursor: &GatewaySession, rebuild_snapshot: bool) {
        tracing::info!(
            msg = "gateway_deploy_replay",
            deploy_id = DEPLOY_ID,
            session_digest = session_digest(&cursor.session_id),
            offered_sequence = self.offered_sequence,
            resumed_sequence = cursor.sequence,
            resume_unix_ms = cursor.updated_at_ms,
            replayed_events = self.replayed_events,
            sequence_gaps = self.sequence_gaps,
            rebuild_snapshot,
            "gateway deploy replay committed",
        );
    }
}

fn session_digest(session_id: &str) -> String {
    hex::encode(
        Sha256::new()
            .chain_update(b"gateway-deploy:")
            .chain_update(session_id.as_bytes())
            .finalize(),
    )
}

impl RestartObserver {
    pub(crate) fn for_startup(saved: Option<&GatewaySession>, shard: &Shard) -> Self {
        tracing::info!(
            msg = "gateway_deploy_open",
            deploy_id = DEPLOY_ID,
            "gateway deploy socket opening"
        );
        let replay = saved
            .filter(|cursor| {
                shard.session().is_some_and(|session| {
                    session.id() == cursor.session_id && session.sequence() == cursor.sequence
                })
            })
            .map(|cursor| RestartReplay {
                offered_sequence: cursor.sequence,
                replayed_events: 0,
                sequence_gaps: 0,
            });
        Self {
            replay,
            active_cursor: None,
        }
    }

    pub(crate) fn interrupted(&mut self) {
        self.active_cursor = None;
    }

    // Called only for validated, non-duplicate sequence numbers. Until
    // RESUMED, those in the saved session are replayed dispatches.
    pub(crate) fn dispatch(
        &mut self,
        cursor: &GatewaySession,
        kind: Option<&str>,
        same_session: bool,
        active: bool,
        missed: u64,
    ) -> Option<RestartReplay> {
        if active {
            match self.active_cursor.as_mut() {
                Some((session, sequence)) if *session == cursor.session_id => {
                    *sequence = cursor.sequence;
                }
                _ => self.active_cursor = Some((cursor.session_id.clone(), cursor.sequence)),
            }
        }
        if kind == Some("READY") || !same_session {
            self.replay = None;
        }
        let replay = self.replay.as_mut()?;
        replay.sequence_gaps = replay.sequence_gaps.saturating_add(missed);
        if kind == Some("RESUMED") {
            self.replay.take()
        } else {
            replay.replayed_events = replay.replayed_events.saturating_add(1);
            None
        }
    }
}

impl Drop for RestartObserver {
    fn drop(&mut self) {
        if let Some((session, sequence)) = &self.active_cursor {
            tracing::info!(
                msg = "gateway_socket_dropped",
                deploy_id = DEPLOY_ID,
                session_digest = session_digest(session),
                last_received_sequence = sequence,
                disconnect_unix_ms = two_bot_core::funnel::now_millis_for_test(),
                "gateway socket dropped",
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use twilight_gateway::Intents;

    fn cursor(sequence: u64) -> GatewaySession {
        GatewaySession {
            session_id: "fixture-private-session".to_owned(),
            sequence,
            resume_url: "wss://gateway.discord.gg".to_owned(),
            updated_at_ms: 1234,
        }
    }

    #[tokio::test]
    async fn cold_replay_logs_dispatches_and_sequence_gaps_once() {
        let captured = crate::logging::Capture::default();
        tracing::subscriber::with_default(
            crate::logging::capture_subscriber(captured.clone()),
            || {
                let saved = cursor(40);
                let shard = crate::gateway::build_shard(
                    "fixture".to_owned(),
                    Intents::GUILDS,
                    Some(&saved),
                    None,
                );
                let mut observer = RestartObserver::for_startup(Some(&saved), &shard);
                assert!(observer
                    .dispatch(&cursor(41), Some("MESSAGE_CREATE"), true, false, 0)
                    .is_none());
                assert!(observer
                    .dispatch(&cursor(43), Some("PRESENCE_UPDATE"), true, false, 1)
                    .is_none());
                let marker = cursor(44);
                observer
                    .dispatch(&marker, Some("RESUMED"), true, true, 0)
                    .expect("count the committed cold replay")
                    .committed(&marker, true);
                assert!(observer
                    .dispatch(&cursor(45), Some("RESUMED"), true, true, 0)
                    .is_none());
            },
        );
        let lines = captured.lines();
        assert_eq!(lines[0]["msg"], "gateway_deploy_open");
        assert_eq!(lines[1]["msg"], "gateway_deploy_replay");
        assert_eq!(lines[1]["offered_sequence"], 40);
        assert_eq!(lines[1]["resumed_sequence"], 44);
        assert_eq!(lines[1]["resume_unix_ms"], 1234);
        assert_eq!(lines[1]["replayed_events"], 2);
        assert_eq!(lines[1]["sequence_gaps"], 1);
        assert_eq!(lines[1]["rebuild_snapshot"], true);
        assert_eq!(lines[2]["msg"], "gateway_socket_dropped");
        assert_eq!(lines[2]["last_received_sequence"], 45);
        assert_eq!(lines[1]["session_digest"], lines[2]["session_digest"]);
        assert!(!captured.text().contains("fixture-private-session"));
        assert_eq!(lines.len(), 3);
    }

    #[tokio::test]
    async fn fresh_identify_cancels_replay_and_interruption_clears_active_socket() {
        let captured = crate::logging::Capture::default();
        tracing::subscriber::with_default(
            crate::logging::capture_subscriber(captured.clone()),
            || {
                let saved = cursor(40);
                let shard = crate::gateway::build_shard(
                    "fixture".to_owned(),
                    Intents::GUILDS,
                    Some(&saved),
                    None,
                );
                let mut observer = RestartObserver::for_startup(Some(&saved), &shard);
                let mut new = cursor(1);
                new.session_id = "fresh-session".to_owned();
                assert!(observer
                    .dispatch(&new, Some("READY"), false, true, 0)
                    .is_none());
                assert!(observer
                    .dispatch(&new, Some("RESUMED"), true, true, 0)
                    .is_none());
                observer.interrupted();
            },
        );
        let lines = captured.lines();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["msg"], "gateway_deploy_open");
    }
}
