use std::{borrow::Cow, collections::HashSet, num::NonZeroU16};

use davey::{DaveSession, ProposalsOperationType};
use serde_json::{json, Value};
use tokio_websockets::Message;

use crate::{json_message, Failure};

#[derive(Default)]
pub struct Dave {
    session: Option<DaveSession>,
    transition: Option<u16>,
    members: HashSet<u64>,
}

impl Dave {
    pub fn start(&mut self, user: u64, channel: u64) -> Result<Message, Failure> {
        let mut session =
            DaveSession::new(NonZeroU16::MIN, user, channel, None).map_err(|_| Failure::Dave)?;
        let package = session.create_key_package().map_err(|_| Failure::Dave)?;
        self.session = Some(session);
        self.transition = None;
        self.members.insert(user);
        Ok(Message::binary([&[26], package.as_slice()].concat()))
    }

    pub fn control(&mut self, op: u8, data: &Value) -> Result<(), Failure> {
        match op {
            11 => {
                let users = serde_json::from_value::<Vec<String>>(data["user_ids"].clone())
                    .map_err(|_| Failure::Protocol)?;
                for user in users {
                    self.members
                        .insert(user.parse().map_err(|_| Failure::Protocol)?);
                }
            }
            13 => {
                let user = data["user_id"]
                    .as_str()
                    .and_then(|id| id.parse().ok())
                    .ok_or(Failure::Protocol)?;
                self.members.remove(&user);
            }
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
            (25, data) => session
                .set_external_sender(data)
                .map_err(|_| Failure::Dave)?,
            (27, [kind, proposals @ ..]) => {
                let kind = match kind {
                    0 => ProposalsOperationType::APPEND,
                    1 => ProposalsOperationType::REVOKE,
                    _ => return Err(Failure::Protocol),
                };
                let members: Vec<_> = self.members.iter().copied().collect();
                if let Some(result) = session
                    .process_proposals(kind, proposals, Some(&members))
                    .map_err(|_| Failure::Dave)?
                {
                    return Ok(Some(Message::binary(
                        [
                            &[28],
                            &result.commit[..],
                            result.welcome.as_deref().unwrap_or_default(),
                        ]
                        .concat(),
                    )));
                }
            }
            (29 | 30, [high, low, mls @ ..]) => {
                if op == 29 {
                    session.process_commit(mls).map_err(|_| Failure::Dave)?;
                } else {
                    session.process_welcome(mls).map_err(|_| Failure::Dave)?;
                }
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
        self.transition.is_none() && self.session.as_ref().is_some_and(DaveSession::is_ready)
    }

    pub fn protect<'a>(&mut self, opus: &'a [u8]) -> Result<Cow<'a, [u8]>, Failure> {
        if !self.ready() {
            return Err(Failure::Dave);
        }
        self.session
            .as_mut()
            .ok_or(Failure::Dave)?
            .encrypt_opus(opus)
            .map_err(|_| Failure::Dave)
    }
}
