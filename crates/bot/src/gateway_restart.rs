//! Correlate a socket drop with a committed replay on the next deployment.

use std::sync::Arc;

use sha2::{Digest, Sha256};
use twilight_gateway::Shard;
use two_bot_core::gateway_session::GatewaySession;

use crate::membership::Membership;

const DEPLOY_ID: &str = match option_env!("BOT_DEPLOY_ID") {
    Some(id) => id,
    None => "unknown",
};

#[derive(Default)]
pub(crate) struct RestartObserver {
    replay: Option<RestartReplay>,
    active_cursor: Option<(String, u64)>,
    membership: Option<Arc<Membership>>,
    connected_at: Option<tokio::time::Instant>,
    /// Since when the bot may have missed events on its way to a new session.
    refresh_began: Option<tokio::time::Instant>,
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
    pub(crate) fn for_startup(
        saved: Option<&GatewaySession>,
        shard: &Shard,
        membership: Option<Arc<Membership>>,
    ) -> Self {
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
            membership,
            connected_at: None,
            refresh_began: None,
        }
    }

    /// Discord opened a connection. RESUME or IDENTIFY follows.
    pub(crate) fn connected(&mut self, at: tokio::time::Instant) {
        self.interrupted();
        self.connected_at = Some(at);
    }

    pub(crate) fn interrupted(&mut self) {
        self.active_cursor = None;
        if let Some(membership) = &self.membership {
            membership.disconnected();
        }
    }

    /// The bot leaves the resumed session for a new one. It read everything Discord
    /// sent up to `read_until`. `None` if Discord never confirmed that: then only what
    /// came before RESUMED is certain, and Discord sent that after it connected.
    /// `unread`: Discord did not confirm in time that nothing more was on its way.
    /// Nobody can say how much was sent after that and before the new session opens.
    pub(crate) fn refreshes(
        &mut self,
        skipped: u64,
        unread: bool,
        read_until: Option<tokio::time::Instant>,
        unfinished_rsvps: usize,
    ) {
        self.refresh_began = read_until.or(self.connected_at);
        if skipped > 0 || unread {
            tracing::warn!(
                msg = "gateway_refresh_lost_events",
                skipped,
                unread,
                "the bot could not keep up before its new gateway session; events were lost"
            );
        }
        tracing::info!(
            msg = "gateway_refresh_started",
            unfinished_rsvps,
            "cold resume committed; requesting voice snapshot via identify"
        );
    }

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
        if let Some(began) = self.refresh_began.take_if(|_| !same_session) {
            tracing::info!(
                msg = "gateway_refresh_finished",
                unobserved_ms = u64::try_from(began.elapsed().as_millis()).unwrap_or(u64::MAX),
                "new gateway session open; events sent in between may be lost"
            );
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
        if let Some(membership) = &self.membership {
            membership.disconnected();
        }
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
