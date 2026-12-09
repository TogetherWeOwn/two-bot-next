use std::{collections::HashSet, num::NonZeroU64};

use music_worker_dave::Session;
use serde_json::{json, Value};
use tokio_websockets::Message;

use crate::{cadence, json_message, Failure};

/// More than any voice channel holds; bounds the recognized-user set.
const MAX_MEMBERS: usize = 1024;
/// Proposal batches libdave may queue before an update applies: bounds its native work.
const MAX_PROPOSALS: usize = 256;

#[derive(Default)]
pub struct Dave {
    session: Option<Session>,
    transition: Option<u16>,
    /// Whether the pending transition already applied its one MLS update.
    applied: bool,
    proposals: usize,
    members: HashSet<NonZeroU64>,
    /// User, channel and SSRC, kept so a sole-member reset can start a new group.
    identity: Option<(u64, u64, u32)>,
    /// The external sender package, which may arrive before the session exists.
    /// The first one is pinned for the connection.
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
        self.applied = false;
        self.proposals = 0;
        Ok(Message::binary([&[26], package.as_slice()].concat()))
    }

    fn recognize(&mut self, user: &str, present: bool) -> Result<(), Failure> {
        let user: NonZeroU64 = user.parse().map_err(|_| Failure::Protocol)?;
        if present {
            if self.members.len() >= MAX_MEMBERS && !self.members.contains(&user) {
                return Err(Failure::Protocol);
            }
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
                // Transition 0 (a sole-member reset) executes immediately. Any
                // other keeps the current key, so it is acknowledged only once one exists.
                if id != 0 && !self.session.as_ref().is_some_and(Session::ready) {
                    return Err(Failure::Dave);
                }
                if id != 0 {
                    return self.prepare(id).map(Some);
                }
            }
            22 => {
                let transition = self.transition.ok_or(Failure::Dave)?;
                if data["transition_id"].as_u64() != Some(u64::from(transition)) {
                    return Err(Failure::Dave);
                }
                self.transition = None;
                self.applied = false;
                cadence::CADENCE.add(cadence::Metric::DaveTransitions, 1);
            }
            24 => {
                let epoch = data["epoch"].as_u64().ok_or(Failure::Protocol)?;
                if data["protocol_version"] != 1 {
                    return Err(Failure::Dave);
                }
                // Epoch 1 starts a new group: discard the old one and offer a fresh key package.
                if epoch == 1 {
                    cadence::CADENCE.add(cadence::Metric::DaveResets, 1);
                    let (user, channel, ssrc) = self.identity.ok_or(Failure::Protocol)?;
                    return self.start(user, channel, ssrc).map(Some);
                }
            }
            _ => {}
        }
        Ok(None)
    }

    pub fn binary(&mut self, op: u8, data: &[u8]) -> Result<Option<Message>, Failure> {
        if op == 25 {
            // Discord may send this before op 4 creates the session. A repeat is
            // ignored; a different sender would rebuild the group around it.
            if let Some(pinned) = &self.sender {
                return if pinned == data {
                    Ok(None)
                } else {
                    Err(Failure::Dave)
                };
            }
            if let Some(session) = self.session.as_mut() {
                session.external_sender(data).map_err(|_| Failure::Dave)?;
            }
            self.sender = Some(data.to_vec());
            return Ok(None);
        }
        let session = self.session.as_mut().filter(|_| self.sender.is_some());
        let Some(session) = session else {
            // Proposals before the local group exists (no session, or no
            // external sender yet) are ignored (DAVE initial group creation).
            return if op == 27 {
                Ok(None)
            } else {
                Err(Failure::Dave)
            };
        };
        match (op, data) {
            (27, [0 | 1, ..]) => {
                self.proposals += 1;
                if self.proposals > MAX_PROPOSALS {
                    return Err(Failure::Dave);
                }
                let output = session.proposals(data).map_err(|_| Failure::Dave)?;
                if !output.is_empty() {
                    return Ok(Some(Message::binary([&[28], output.as_slice()].concat())));
                }
            }
            (29 | 30, [high, low, mls @ ..]) => {
                let id = u16::from_be_bytes([*high, *low]);
                // One update per pending transition, and transition 0 only before
                // the first key: either would otherwise switch keys without a hold.
                if self.transition.is_some_and(|pending| pending != id)
                    || self.applied
                    || (id == 0 && session.ready())
                {
                    return Err(Failure::Dave);
                }
                let applied = session.advance(op == 30, mls).map_err(|_| {
                    if op == 30 {
                        // libdave refused the welcome, including a ratchet tree over the
                        // node limit of the pinned MLS++ build: drop the voice session.
                        tracing::warn!("music dave welcome refused");
                    }
                    Failure::Dave
                })?;
                if applied {
                    self.proposals = 0;
                    if id != 0 {
                        let ready = self.prepare(id)?;
                        self.applied = true;
                        return Ok(Some(ready));
                    }
                }
            }
            _ => return Err(Failure::Protocol),
        }
        Ok(None)
    }

    /// Hold audio until op 22 executes this transition. A different
    /// transition cannot replace one that is still pending.
    fn prepare(&mut self, id: u16) -> Result<Message, Failure> {
        if self.transition.is_some_and(|pending| pending != id) {
            return Err(Failure::Dave);
        }
        self.transition = Some(id);
        Ok(json_message(23, json!({"transition_id": id})))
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
