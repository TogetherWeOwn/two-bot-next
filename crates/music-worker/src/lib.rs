//! Outbound DAVE and UDP transport for the music worker.

pub mod cadence;
pub mod e2ee;
pub mod endpoint;
pub mod gateway;
pub mod playback;
pub mod stream;
pub mod udp;
pub mod voice;

use std::{
    io,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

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
    /// The listener counts only the player's announced-SSRC media read after DAVE is ready and
    /// after discovery.
    pub media_datagrams: u64,
    /// Player only: the SSRC assigned by Discord to this transport.
    pub ssrc: Option<u32>,
    /// Audio frames successfully sent in this playback, excluding ending silence.
    pub sent_frames: usize,
    /// Monotonic time of the first successful audio send, excluding ending silence.
    pub first_audio_sent_at: Option<Instant>,
    /// Listener only: one clear SSRC per player join heard, in observation order.
    pub heard_ssrcs: Vec<u32>,
    /// A voice session ended before its own exit was observed, so the counts are incomplete.
    pub unobserved: bool,
}

impl Stats {
    /// Add inbound media datagrams. A counter that cannot grow is an invalid measurement.
    pub fn add_media(&mut self, count: u64) {
        match self.media_datagrams.checked_add(count) {
            Some(total) => self.media_datagrams = total,
            None => self.unobserved = true,
        }
    }

    /// Count one voice gateway close with 4017, with the same overflow rule as `add_media`.
    pub fn count_close_4017(&mut self) {
        match self.close_4017.checked_add(1) {
            Some(total) => self.close_4017 = total,
            None => self.unobserved = true,
        }
    }
}

pub fn start_to_audio_ms(accepted: Instant, sent: Instant) -> u64 {
    u64::try_from(sent.duration_since(accepted).as_millis()).unwrap_or(u64::MAX)
}

/// Milliseconds from a member's request (Unix milliseconds) to the first audio send.
pub fn play_to_audio_ms(requested_at_ms: u64, sent: SystemTime) -> u64 {
    let sent = sent
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    u64::try_from(sent)
        .unwrap_or(u64::MAX)
        .saturating_sub(requested_at_ms)
}

#[derive(Clone, Copy, Debug)]
pub enum Failure {
    Audio,
    /// NNTune refused the account key, so no track in this channel can play.
    Refused,
    Config,
    Gateway,
    Timeout,
    Socket,
    Protocol,
    Dave,
    /// Discord never confirmed the leave, so the bot may still be in the voice channel.
    Leave,
    /// Listener only: it left cleanly, but a count was cut short or invalid, so there is no measurement.
    Unobserved,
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
