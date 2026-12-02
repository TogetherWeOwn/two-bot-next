//! Outbound DAVE and UDP transport for the music worker.

pub mod udp;

use std::io;

use twilight_model::{gateway::payload::outgoing::UpdateVoiceState, id::Id};

#[derive(Clone, Copy, Debug)]
pub enum Failure {
    Socket,
    Protocol,
    Dave,
}

impl From<io::Error> for Failure {
    fn from(_: io::Error) -> Self {
        Self::Socket
    }
}

pub fn voice_state(guild: u64, channel: Option<u64>) -> UpdateVoiceState {
    UpdateVoiceState::new(Id::new(guild), channel.map(Id::new), true, false)
}

#[cfg(test)]
mod tests;
