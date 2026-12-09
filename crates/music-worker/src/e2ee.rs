use std::{collections::HashSet, num::NonZeroU64};

use music_worker_dave::Session;
use serde_json::{json, Value};
use tokio_websockets::Message;

use crate::{cadence, json_message, Failure};

/// More than any voice channel holds; bounds the recognized-user set.
const MAX_MEMBERS: usize = 1024;
/// Proposal batches libdave may queue before an update applies: bounds its native work.
const MAX_PROPOSALS: usize = 256;

/// Where a DAVE refusal came from, by the code `refuse` logs and keeps in the cadence.
pub(crate) const PROTECT: usize = 21;
const SITES: [&str; 22] = [
    "",
    "session_new",
    "recognize_start",
    "sender_start",
    "package",
    "recognize",
    "downgrade_prepare",
    "prepare_before_key",
    "execute_unprepared",
    "execute_wrong_id",
    "downgrade_epoch",
    "sender_changed",
    "sender_apply",
    "binary_without_session",
    "too_many_proposals",
    "proposals",
    "commit_out_of_order",
    "commit_or_welcome_refused",
    "prepare_replaces_pending",
    "not_ready",
    "session_missing",
    "protect",
];

/// Every DAVE refusal ends the voice session, so it says which check refused.
pub(crate) fn refuse(site: usize) -> Failure {
    tracing::warn!(site = SITES[site], "music dave refused");
    cadence::CADENCE.set(cadence::Metric::DaveRefusedAt, site as u64);
    Failure::Dave
}

#[derive(Default)]
pub struct Dave {
    session: Option<Session>,
    transition: Option<u16>,
    /// Whether the pending transition already applied its one MLS update.
    applied: bool,
    proposals: usize,
    /// When the pending transition was acknowledged; audio is held until it executes.
    held: Option<std::time::Instant>,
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
        let mut session = Session::new(user, channel, ssrc).map_err(|_| refuse(1))?;
        for &member in &self.members {
            session
                .recognize(member.get(), true)
                .map_err(|_| refuse(2))?;
        }
        if let Some(sender) = &self.sender {
            session.external_sender(sender).map_err(|_| refuse(3))?;
        }
        let package = session.package().map_err(|_| refuse(4))?;
        self.session = Some(session);
        self.transition = None;
        self.held = None;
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
                .map_err(|_| refuse(5))?;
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
            21 if data["protocol_version"] != 1 => return Err(refuse(6)),
            21 => {
                let id = data["transition_id"].as_u64().ok_or(Failure::Protocol)?;
                let id = u16::try_from(id).map_err(|_| Failure::Protocol)?;
                // Transition 0 (a sole-member reset) executes immediately. Any
                // other keeps the current key, so it is acknowledged only once one exists.
                if id != 0 && !self.session.as_ref().is_some_and(Session::ready) {
                    return Err(refuse(7));
                }
                if id != 0 {
                    return self.prepare(id).map(Some);
                }
            }
            22 => {
                let transition = self.transition.ok_or_else(|| refuse(8))?;
                if data["transition_id"].as_u64() != Some(u64::from(transition)) {
                    return Err(refuse(9));
                }
                self.transition = None;
                self.applied = false;
                cadence::CADENCE.add(cadence::Metric::DaveTransitions, 1);
                if let Some(held) = self.held.take() {
                    cadence::CADENCE.max(cadence::Metric::DaveHoldMaxUs, held.elapsed());
                }
            }
            24 => {
                let epoch = data["epoch"].as_u64().ok_or(Failure::Protocol)?;
                if data["protocol_version"] != 1 {
                    return Err(refuse(10));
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
                    Err(refuse(11))
                };
            }
            if let Some(session) = self.session.as_mut() {
                session.external_sender(data).map_err(|_| refuse(12))?;
            }
            self.sender = Some(data.to_vec());
            return Ok(None);
        }
        let session = self.session.as_mut().filter(|_| self.sender.is_some());
        let Some(session) = session else {
            // Proposals before the local group exists (no session, or no
            // external sender yet) are ignored (DAVE initial group creation).
            return if op == 27 { Ok(None) } else { Err(refuse(13)) };
        };
        match (op, data) {
            (27, [0 | 1, ..]) => {
                self.proposals += 1;
                if self.proposals > MAX_PROPOSALS {
                    return Err(refuse(14));
                }
                let output = session.proposals(data).map_err(|_| refuse(15))?;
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
                    return Err(refuse(16));
                }
                let applied = session.advance(op == 30, mls).map_err(|_| refuse(17))?;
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
            return Err(refuse(18));
        }
        self.transition = Some(id);
        self.held.get_or_insert_with(std::time::Instant::now);
        Ok(json_message(23, json!({"transition_id": id})))
    }

    pub fn ready(&self) -> bool {
        self.transition.is_none() && self.session.as_ref().is_some_and(Session::ready)
    }

    pub fn active_session(&mut self) -> Result<&mut Session, Failure> {
        if !self.ready() {
            return Err(refuse(19));
        }
        self.session.as_mut().ok_or_else(|| refuse(20))
    }
}
