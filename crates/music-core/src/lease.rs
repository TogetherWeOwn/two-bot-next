const TTL_SECS: u64 = 90;

#[derive(Clone, Copy, Eq, PartialEq)]
pub struct Session {
    pub guild: u64,
    pub identity: u64,
    pub channel: u64,
    pub epoch: u64,
}

/// One guild's slot for one bot identity. Persist its epoch even when vacant.
pub struct Lease {
    guild: u64,
    identity: u64,
    epoch: u64,
    // A held session without an expiry is stopping.
    active: Option<(Session, Option<u64>)>,
}

impl Lease {
    pub fn new(guild: u64, identity: u64, last_epoch: u64) -> Self {
        Self {
            guild,
            identity,
            epoch: last_epoch,
            active: None,
        }
    }

    pub fn assign(&mut self, channel: u64, now: u64) -> Option<Session> {
        if let Some((session, _)) = self.active {
            return (session.channel == channel && self.expires_at(session, now).is_some())
                .then_some(session);
        }
        let expires = now.checked_add(TTL_SECS)?;
        self.epoch = self.epoch.checked_add(1)?;
        let session = Session {
            guild: self.guild,
            identity: self.identity,
            channel,
            epoch: self.epoch,
        };
        self.active = Some((session, Some(expires)));
        Some(session)
    }

    pub fn expires_at(&self, session: Session, now: u64) -> Option<u64> {
        let (active, expires) = self.active?;
        expires.filter(|expires| active == session && now < *expires)
    }

    pub fn renew(&mut self, session: Session, now: u64) -> Option<u64> {
        self.expires_at(session, now)?;
        let expires = now.checked_add(TTL_SECS)?;
        self.active = Some((session, Some(expires)));
        Some(expires)
    }

    pub fn begin_stop(&mut self, session: Session) -> bool {
        if self.active.is_none_or(|(active, _)| active != session) {
            return false;
        }
        self.active = Some((session, None));
        true
    }

    pub fn confirm_exit(&mut self, session: Session) -> bool {
        if self.active != Some((session, None)) {
            return false;
        }
        self.active = None;
        true
    }
}
