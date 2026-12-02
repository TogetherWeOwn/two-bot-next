//! Outbound DAVE and UDP transport for the music worker.

pub mod udp;

use std::io;

use twilight_model::{
    gateway::payload::outgoing::UpdateVoiceState,
    id::{
        marker::{ChannelMarker, GuildMarker},
        Id,
    },
};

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

pub fn voice_state(guild: Id<GuildMarker>, channel: Option<Id<ChannelMarker>>) -> UpdateVoiceState {
    UpdateVoiceState::new(guild, channel, true, false)
}

#[cfg(test)]
mod tests;
