//! Outbound DAVE and UDP transport for the music worker.

pub mod e2ee;
pub mod udp;

use std::io;

use serde_json::{json, Value};
use tokio_websockets::Message;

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

pub fn json_message(op: u8, data: Value) -> Message {
    Message::text(json!({"op": op, "d": data}).to_string())
}

#[cfg(test)]
mod tests;
