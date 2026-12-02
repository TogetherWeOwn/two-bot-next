//! Outbound DAVE and UDP transport for the music worker.

pub mod e2ee;
pub mod gateway;
pub mod udp;
mod voice;

use std::io;

use serde_json::{json, Value};
use tokio_websockets::Message;
use twilight_model::{gateway::payload::outgoing::UpdateVoiceState, id::Id};

pub const LOG_FILTER: &str = "off,music_worker=info";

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

pub fn voice_state(guild: u64, channel: Option<u64>) -> UpdateVoiceState {
    UpdateVoiceState::new(Id::new(guild), channel.map(Id::new), true, false)
}

#[cfg(test)]
mod tests;
