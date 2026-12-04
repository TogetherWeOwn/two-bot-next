//! Outbound DAVE and UDP transport for the standalone music worker.

pub mod e2ee;
pub mod endpoint;
pub mod gateway;
pub mod playback;
pub mod stream;
pub mod udp;
pub mod voice;

use std::io;

use serde_json::{json, Value};
use tokio_websockets::Message;
use twilight_model::{
    gateway::payload::outgoing::UpdateVoiceState,
    id::{
        marker::{ChannelMarker, GuildMarker},
        Id,
    },
};

pub const LOG_FILTER: &str = "off,music_worker=info";

/// Qualification counters for one container run (plan §4.4, Phase 4c).
#[derive(Clone, Debug, Default)]
pub struct Stats {
    /// Voice gateway closes with 4017 (DAVE required), retried or not.
    pub close_4017: u32,
    /// Inbound UDP datagrams other than keepalive echoes, discovery replies and receiver reports.
    pub media_datagrams: u64,
    /// Player only: the SSRC assigned by Discord to this transport.
    pub ssrc: Option<u32>,
    /// Audio frames successfully sent in this playback, excluding ending silence.
    pub sent_frames: usize,
    /// Listener only: one clear SSRC per player join heard, in observation order.
    pub heard_ssrcs: Vec<u32>,
    /// A voice session ended before its own exit was observed, so the counts are incomplete.
    pub unobserved: bool,
}

#[derive(Clone, Copy, Debug)]
pub enum Failure {
    Audio,
    Config,
    Gateway,
    Timeout,
    Socket,
    Protocol,
    Dave,
}

impl From<io::Error> for Failure {
    fn from(_: io::Error) -> Self {
        Self::Socket
    }
}

pub fn json_message(op: u8, data: Value) -> Message {
    Message::text(json!({"op": op, "d": data}).to_string())
}

pub fn voice_state(guild: Id<GuildMarker>, channel: Option<Id<ChannelMarker>>) -> UpdateVoiceState {
    UpdateVoiceState::new(guild, channel, true, false)
}

#[cfg(test)]
mod tests;
