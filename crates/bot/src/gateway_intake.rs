//! The choices and menus that members opened and the bot has not finished. A full intake
//! refuses the next one. It never ends the connection.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use twilight_model::id::{marker::UserMarker, Id};

/// Enough for a member who changes their mind twice. The next member in the queue waits
/// for no more than these.
const PER_MEMBER: usize = 3;
/// As many as the bot can acknowledge in time. Also the most members it tells at once
/// that it refused their choice.
const IN_ALL: usize = 32;

type Key = Option<Id<UserMarker>>;

#[derive(Clone, Default)]
pub(crate) struct Intake(Arc<Mutex<HashMap<Key, Member>>>);

/// A member with nothing open and no refusal on its way has no entry.
#[derive(Default)]
struct Member {
    open: usize,
    refusal: Refusal,
}

/// A rush gets one answer. It ends when the member has nothing open any more.
#[derive(Default, PartialEq)]
enum Refusal {
    #[default]
    None,
    Sending,
    Sent,
}

pub(crate) enum Admission {
    Open(Place),
    /// Refused, and the member has to hear it.
    Tell(Place),
    /// Refused. The member heard it for this rush, or too many others are hearing it.
    Refuse,
}

/// What the intake made of a dispatch.
pub(crate) enum Choice {
    /// Not a choice, or none of ours.
    None,
    Refused,
    /// The place goes along until the choice ends.
    Open(Place),
}

impl Intake {
    pub(crate) fn admit(&self, member: Key) -> Admission {
        let mut members = self.members();
        let open: usize = members.values().map(|member| member.open).sum();
        let telling = members
            .values()
            .filter(|member| member.refusal == Refusal::Sending)
            .count();
        let (mine, refusal) = members
            .get(&member)
            .map_or((0, &Refusal::None), |entry| (entry.open, &entry.refusal));
        let place = |refusal| Place {
            intake: self.clone(),
            member,
            refusal,
        };
        if mine < PER_MEMBER && open < IN_ALL {
            members.entry(member).or_default().open += 1;
            Admission::Open(place(false))
        } else if *refusal == Refusal::None && telling < IN_ALL {
            members.entry(member).or_default().refusal = Refusal::Sending;
            Admission::Tell(place(true))
        } else {
            Admission::Refuse
        }
    }

    fn members(&self) -> MutexGuard<'_, HashMap<Key, Member>> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }
}

/// One open choice, or one refusal on its way. Dropping it makes room, also in a panic.
pub(crate) struct Place {
    intake: Intake,
    member: Key,
    refusal: bool,
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut members = self.intake.members();
        let Some(member) = members.get_mut(&self.member) else {
            return;
        };
        if self.refusal {
            member.refusal = Refusal::Sent;
        } else {
            member.open -= 1;
        }
        if member.open == 0 && member.refusal != Refusal::Sending {
            members.remove(&self.member);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(id: usize) -> Key {
        Some(Id::new(id as u64 + 1))
    }

    fn open(intake: &Intake, id: usize) -> Place {
        match intake.admit(member(id)) {
            Admission::Open(place) => place,
            _ => panic!("member {id} has room"),
        }
    }

    fn tell(intake: &Intake, id: usize) -> Place {
        match intake.admit(member(id)) {
            Admission::Tell(place) => place,
            _ => panic!("member {id} has to hear it"),
        }
    }

    fn refused(intake: &Intake, id: usize) -> bool {
        matches!(intake.admit(member(id)), Admission::Refuse)
    }

    #[test]
    fn a_rush_takes_only_the_room_of_its_member_and_gets_one_answer() {
        let intake = Intake::default();
        let mut hasty: Vec<Place> = (0..PER_MEMBER).map(|_| open(&intake, 0)).collect();
        let answer = tell(&intake, 0);
        assert!(refused(&intake, 0));
        let _other = open(&intake, 1);
        drop(answer);
        assert!(refused(&intake, 0), "one answer for the whole rush");

        hasty.pop();
        hasty.push(open(&intake, 0));
        assert!(refused(&intake, 0), "the rush goes on");
        hasty.clear();
        let _hasty: Vec<Place> = (0..PER_MEMBER).map(|_| open(&intake, 0)).collect();
        drop(tell(&intake, 0));
    }

    #[test]
    fn a_full_intake_tells_a_bounded_number_of_members_and_empties_again() {
        let intake = Intake::default();
        let places: Vec<Place> = (0..IN_ALL).map(|id| open(&intake, id)).collect();
        let answers: Vec<Place> = (IN_ALL..2 * IN_ALL).map(|id| tell(&intake, id)).collect();
        assert!(refused(&intake, 2 * IN_ALL));
        drop(answers);
        drop(tell(&intake, 2 * IN_ALL));
        drop(places);
        assert!(intake.members().is_empty());
    }

    #[tokio::test]
    async fn a_panic_gives_the_place_back() {
        let intake = Intake::default();
        for _ in 0..=PER_MEMBER {
            let place = open(&intake, 0);
            let acknowledgement = tokio::spawn(async move {
                let _place = place;
                panic!("fixture");
            });
            assert!(acknowledgement.await.unwrap_err().is_panic());
        }
        assert!(intake.members().is_empty());
    }
}
