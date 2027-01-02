//! How RSVP work from before a restart gives way to newer presses. Needs no database, as
//! [`crate::executor`] does not.

use std::collections::HashMap;

use tokio::sync::watch;

/// RSVP work that others give way to.
#[derive(Debug, Default)]
pub struct Urgent {
    pub work: usize,
    /// Presses that wait for their acknowledgement and give way only to `work`. Discord
    /// forgets them soon, so everything else gives way to them too.
    pub acknowledgements: usize,
    /// How much urgent work waits for what these members pressed before.
    pub members: HashMap<u64, usize>,
}

/// Work that starts no step while there is urgent work, unless that waits for it.
#[derive(Clone, Debug)]
pub struct GiveWay {
    urgent: watch::Receiver<Urgent>,
    member: Option<u64>,
    acknowledges: bool,
}

impl GiveWay {
    #[must_use]
    pub fn new(urgent: watch::Receiver<Urgent>, member: Option<u64>) -> Self {
        Self {
            urgent,
            member,
            acknowledges: false,
        }
    }

    /// For an acknowledgement, which does not wait for others.
    #[must_use]
    pub fn acknowledging(self) -> Self {
        Self {
            acknowledges: true,
            ..self
        }
    }

    fn may_go(&self, urgent: &Urgent) -> bool {
        let member = self.member.as_ref();
        let first = self.acknowledges || urgent.acknowledgements == 0;
        (urgent.work == 0 && first)
            || member.is_some_and(|member| urgent.members.contains_key(member))
    }

    #[must_use]
    pub fn is_clear(&self) -> bool {
        self.may_go(&self.urgent.borrow())
    }

    pub async fn clear(&self) {
        let mut urgent = self.urgent.clone();
        let _ = urgent.wait_for(|urgent| self.may_go(urgent)).await;
    }
}
