#[derive(Clone, Copy, Eq, PartialEq)]
pub struct Session {
    pub guild: u64,
    pub identity: u64,
    pub channel: u64,
    pub epoch: u64,
}

/// One slot per guild and identity. Retain the last session's epoch when vacant.
pub struct Lease {
    session: Session,
    // Vacant, stopping, or held until this millisecond.
    expiry: Option<Option<u64>>,
}

impl Lease {
    pub fn vacant(session: Session) -> Self {
        Self {
            session,
            expiry: None,
        }
    }

    pub fn assign(&mut self, channel: u64, now: u64) -> Option<Session> {
        if self.expiry.is_some() {
            self.expires_at(self.session, now)?;
            return (self.session.channel == channel).then_some(self.session);
        }
        let expiry = now.checked_add(90_000)?;
        self.session.epoch = self.session.epoch.checked_add(1)?;
        self.session.channel = channel;
        self.expiry = Some(Some(expiry));
        Some(self.session)
    }

    pub fn expires_at(&self, session: Session, now: u64) -> Option<u64> {
        self.expiry
            .flatten()
            .filter(|expiry| session == self.session && now < *expiry)
    }

    pub fn renew(&mut self, session: Session, now: u64) -> Option<u64> {
        self.expires_at(session, now)?;
        let expiry = now.checked_add(90_000)?;
        self.expiry = Some(Some(expiry));
        Some(expiry)
    }

    pub fn begin_stop(&mut self, session: Session) -> bool {
        if self.session != session || self.expiry.is_none() {
            return false;
        }
        self.expiry = Some(None);
        true
    }

    pub fn confirm_exit(&mut self, session: Session) -> bool {
        if self.session != session || self.expiry != Some(None) {
            return false;
        }
        self.expiry = None;
        true
    }
}
