//! Outbound DAVE and UDP transport for the music worker.

pub mod e2ee;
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

#[derive(Clone, Copy, Debug)]
pub enum Failure {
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
