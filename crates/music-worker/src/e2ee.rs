use std::collections::HashSet;

use music_worker_dave::Session;
use serde_json::{json, Value};
use tokio_websockets::Message;

use crate::{json_message, Failure};

#[derive(Default)]
pub struct Dave {
    session: Option<Session>,
    transition: Option<u16>,
    members: HashSet<u64>,
}

impl Dave {
    pub fn start(&mut self, user: u64, channel: u64, ssrc: u32) -> Result<Message, Failure> {
        let mut session = Session::new(user, channel, ssrc).map_err(|_| Failure::Dave)?;
        for &member in &self.members {
            session.recognize(member, true).map_err(|_| Failure::Dave)?;
        }
        let package = session.package().map_err(|_| Failure::Dave)?;
        self.session = Some(session);
        self.transition = None;
        Ok(Message::binary([&[26], package.as_slice()].concat()))
    }

    fn recognize(&mut self, user: &str, present: bool) -> Result<(), Failure> {
        let user = user.parse().map_err(|_| Failure::Protocol)?;
        if present {
            self.members.insert(user);
        } else {
            self.members.remove(&user);
        }
        if let Some(session) = self.session.as_mut() {
            session
                .recognize(user, present)
                .map_err(|_| Failure::Dave)?;
        }
        Ok(())
    }

    pub fn control(&mut self, op: u8, data: &Value) -> Result<(), Failure> {
        match op {
            11 => {
                let users = data["user_ids"].as_array().ok_or(Failure::Protocol)?;
                for user in users {
                    self.recognize(user.as_str().ok_or(Failure::Protocol)?, true)?;
                }
            }
            13 => self.recognize(data["user_id"].as_str().ok_or(Failure::Protocol)?, false)?,
            21 => return Err(Failure::Dave), // This staging path only plays with DAVE active.
            22 => {
                let transition = self.transition.take().ok_or(Failure::Dave)?;
                if data["transition_id"].as_u64() != Some(u64::from(transition)) {
                    return Err(Failure::Dave);
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub fn binary(&mut self, op: u8, data: &[u8]) -> Result<Option<Message>, Failure> {
        let session = self.session.as_mut().ok_or(Failure::Dave)?;
        match (op, data) {
            (25, data) => session.external_sender(data).map_err(|_| Failure::Dave)?,
            (27, [0 | 1, ..]) => {
                let output = session.proposals(data).map_err(|_| Failure::Dave)?;
                if !output.is_empty() {
                    return Ok(Some(Message::binary([&[28], output.as_slice()].concat())));
                }
            }
            (29 | 30, [high, low, mls @ ..]) => {
                session.advance(op == 30, mls).map_err(|_| Failure::Dave)?;
                let id = u16::from_be_bytes([*high, *low]);
                if id != 0 {
                    self.transition = Some(id);
                    return Ok(Some(json_message(23, json!({"transition_id": id}))));
                }
            }
            _ => return Err(Failure::Protocol),
        }
        Ok(None)
    }

    pub fn ready(&self) -> bool {
        self.transition.is_none() && self.session.as_ref().is_some_and(Session::ready)
    }

    pub fn protect(&mut self, opus: &[u8]) -> Result<Vec<u8>, Failure> {
        if !self.ready() {
            return Err(Failure::Dave);
        }
        self.session
            .as_mut()
            .ok_or(Failure::Dave)?
            .protect(opus)
            .map_err(|_| Failure::Dave)
    }
}
