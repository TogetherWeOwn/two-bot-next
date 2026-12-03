use std::{collections::HashSet, num::NonZeroU64};

use music_worker_dave::Session;
use serde_json::{json, Value};
use tokio_websockets::Message;

use crate::{json_message, Failure};

#[derive(Default)]
pub struct Dave {
    session: Option<Session>,
    transition: Option<u16>,
    members: HashSet<NonZeroU64>,
    /// User, channel and SSRC, kept so a sole-member reset can start a new group.
    identity: Option<(u64, u64, u32)>,
    /// The external sender package, which may arrive before the session exists.
    sender: Option<Vec<u8>>,
}

impl Dave {
    pub fn start(&mut self, user: u64, channel: u64, ssrc: u32) -> Result<Message, Failure> {
        self.identity = Some((user, channel, ssrc));
        let mut session = Session::new(user, channel, ssrc).map_err(|_| Failure::Dave)?;
        for &member in &self.members {
            session
                .recognize(member.get(), true)
                .map_err(|_| Failure::Dave)?;
        }
        if let Some(sender) = &self.sender {
            session.external_sender(sender).map_err(|_| Failure::Dave)?;
        }
        let package = session.package().map_err(|_| Failure::Dave)?;
        self.session = Some(session);
        self.transition = None;
        Ok(Message::binary([&[26], package.as_slice()].concat()))
    }

    fn recognize(&mut self, user: &str, present: bool) -> Result<(), Failure> {
        let user: NonZeroU64 = user.parse().map_err(|_| Failure::Protocol)?;
        if present {
            self.members.insert(user);
        } else {
            self.members.remove(&user);
        }
        if let Some(session) = self.session.as_mut() {
            session
                .recognize(user.get(), present)
                .map_err(|_| Failure::Dave)?;
        }
        Ok(())
    }

    /// Handles a JSON DAVE opcode, returning any reply to send.
    pub fn control(&mut self, op: u8, data: &Value) -> Result<Option<Message>, Failure> {
        match op {
            11 => {
                let users = data["user_ids"].as_array().ok_or(Failure::Protocol)?;
                for user in users {
                    self.recognize(user.as_str().ok_or(Failure::Protocol)?, true)?;
                }
            }
            13 => self.recognize(data["user_id"].as_str().ok_or(Failure::Protocol)?, false)?,
            // Only DAVE v1 is accepted: a downgrade transition ends the session.
            21 if data["protocol_version"] != 1 => return Err(Failure::Dave),
            21 => {
                let id = data["transition_id"].as_u64().ok_or(Failure::Protocol)?;
                let id = u16::try_from(id).map_err(|_| Failure::Protocol)?;
                // Transition 0 (a sole-member reset) executes immediately.
                if id != 0 {
                    self.transition = Some(id);
                    return Ok(Some(json_message(23, json!({"transition_id": id}))));
                }
            }
            22 => {
                let transition = self.transition.take().ok_or(Failure::Dave)?;
                if data["transition_id"].as_u64() != Some(u64::from(transition)) {
                    return Err(Failure::Dave);
                }
            }
            // Epoch 1 starts a new group: discard the old one and offer a fresh key package.
            24 if data["epoch"] == 1 => {
                let (user, channel, ssrc) = self.identity.ok_or(Failure::Protocol)?;
                return self.start(user, channel, ssrc).map(Some);
            }
            _ => {}
        }
        Ok(None)
    }

    pub fn binary(&mut self, op: u8, data: &[u8]) -> Result<Option<Message>, Failure> {
        if op == 25 {
            // Discord may send this before op 4 creates the session.
            self.sender = Some(data.to_vec());
            if let Some(session) = self.session.as_mut() {
                session.external_sender(data).map_err(|_| Failure::Dave)?;
            }
            return Ok(None);
        }
        let Some(session) = self.session.as_mut() else {
            // Proposals before the local group exists are ignored (DAVE initial group creation).
            return if op == 27 {
                Ok(None)
            } else {
                Err(Failure::Dave)
            };
        };
        match (op, data) {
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

    pub fn active_session(&mut self) -> Result<&mut Session, Failure> {
        if !self.ready() {
            return Err(Failure::Dave);
        }
        self.session.as_mut().ok_or(Failure::Dave)
    }
}
