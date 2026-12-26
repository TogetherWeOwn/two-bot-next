//! Role-menu reactions that wait for a free slot.
//!
//! A reaction carries no interaction token, so a refused one cannot be answered:
//! the member sees their reaction on the message and gets no role. Reactions that
//! find no free slot therefore wait here, and the oldest one that may start goes
//! first. Two actions of one member on the same role never run together, so the
//! last one wins. On a single-choice panel the same holds for every role.

use std::{
    collections::VecDeque,
    sync::{Arc, Weak},
    time::Duration,
};

use crate::{
    interaction_admission::{UserSlot, UserSlots, PER_USER_IN_FLIGHT},
    self_role_handlers::SelfRoleInput,
    self_role_runtime::Selection,
};

/// Reactions one member may have running. They share the member's slots with
/// buttons and commands. A long burst takes many seconds, because the bot spaces
/// its Discord requests, so it leaves one slot for those.
pub(crate) const RUNNING_PER_MEMBER: usize = PER_USER_IN_FLIGHT - 1;
/// Reactions one member may have waiting. Discord allows 20 different reactions
/// on a message, so a member can pick a whole menu at once.
pub(crate) const WAITING_PER_MEMBER: usize = 20;
/// Reactions that may wait in total.
pub(crate) const WAITING_TOTAL: usize = 256;
/// How often waiting reactions look for a free slot. Buttons and commands hold
/// the same member slots, so the end of a reaction is not the only moment one frees.
pub(crate) const RETRY_EVERY: Duration = Duration::from_millis(50);

pub(crate) struct Reaction {
    pub user: u64,
    pub input: SelfRoleInput,
}

impl Reaction {
    fn role(&self) -> Option<&str> {
        let Selection::Reaction { option_key, .. } = &self.input.request.selection else {
            return None;
        };
        let options = &self.input.panel.options;
        let option = options.iter().find(|option| &option.key == option_key)?;
        Some(&option.role_id)
    }

    fn same_role(&self, other: &Self) -> bool {
        self.user == other.user && self.role() == other.role()
    }

    /// True when the later of the two must wait for the earlier one to finish.
    fn ordered_with(&self, other: &Self) -> bool {
        let panel = &self.input.panel;
        self.same_role(other)
            || (self.user == other.user && panel.exclusive && panel.id == other.input.panel.id)
    }
}

/// A started reaction. Dropping it, also when its task is aborted, frees the
/// member slot and lets the next action on the same role start.
pub(crate) struct Turn {
    pub reaction: Reaction,
    _slot: UserSlot,
}

#[derive(Default)]
pub(crate) struct ReactionQueue {
    waiting: VecDeque<Reaction>,
    running: Vec<Weak<Turn>>,
    /// A task is already retrying the waiting reactions.
    pub retrying: bool,
}

impl ReactionQueue {
    /// Reserve capacity before writing the new delivery. At the limit the
    /// oldest waiting action on the same role can be replaced atomically.
    pub fn replacement(&self, reaction: &Reaction) -> Result<Option<&str>, ()> {
        let own = self.waiting.iter().filter(|w| w.user == reaction.user);
        if own.count() < WAITING_PER_MEMBER && self.waiting.len() < WAITING_TOTAL {
            return Ok(None);
        }
        self.waiting
            .iter()
            .find(|w| w.same_role(reaction))
            .map(|w| Some(w.input.request.event_id.as_str()))
            .ok_or(())
    }

    pub fn push(&mut self, reaction: Reaction) -> Option<Reaction> {
        let dropped = match self.replacement(&reaction) {
            Err(()) => return Some(reaction),
            Ok(None) => None,
            Ok(Some(_)) => {
                let index = self.waiting.iter().position(|w| w.same_role(&reaction))?;
                self.waiting.remove(index)
            }
        };
        self.waiting.push_back(reaction);
        dropped
    }

    /// Take the oldest reaction whose member has a free slot and that no earlier
    /// action must finish before.
    pub fn start_next(&mut self, slots: &UserSlots) -> Option<Arc<Turn>> {
        self.running.retain(|turn| turn.strong_count() > 0);
        for index in 0..self.waiting.len() {
            let next = &self.waiting[index];
            let turns = self.running.iter().filter_map(Weak::upgrade);
            let own: Vec<_> = turns.filter(|t| t.reaction.user == next.user).collect();
            if own.len() >= RUNNING_PER_MEMBER
                || own.iter().any(|turn| turn.reaction.ordered_with(next))
                || self.waiting.range(..index).any(|w| w.ordered_with(next))
            {
                continue;
            }
            let Some(slot) = slots.acquire(next.user) else {
                continue;
            };
            let turn = Arc::new(Turn {
                reaction: self.waiting.remove(index)?,
                _slot: slot,
            });
            self.running.push(Arc::downgrade(&turn));
            return Some(turn);
        }
        None
    }

    pub fn is_empty(&self) -> bool {
        self.waiting.is_empty()
    }

    pub fn clear(&mut self) {
        self.waiting.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::self_role_runtime::SelfRoleRequest;
    use two_bot_core::self_roles::{PanelMode, SelfRoleOption, SelfRolePanel};

    /// Member `user` picks role `role`, or takes it off.
    fn reaction(user: u64, role: usize, remove: bool, exclusive: bool) -> Reaction {
        let options = (0..40).map(|role| SelfRoleOption {
            key: role.to_string(),
            label: role.to_string(),
            role_id: format!("role-{role}"),
            permissions: "0".into(),
            emoji: None,
            description: None,
        });
        let panel = SelfRolePanel {
            id: "games".into(),
            channel_id: "1".into(),
            message_id: "2".into(),
            mode: PanelMode::Reaction,
            exclusive,
            color: false,
            options: options.collect(),
        };
        let request = SelfRoleRequest {
            event_id: "event".into(),
            event_order: "order".into(),
            guild_id: "3".into(),
            member_id: user.to_string(),
            channel_id: "1".into(),
            message_id: "2".into(),
            selection: Selection::Reaction {
                option_key: role.to_string(),
                remove,
            },
        };
        let input = SelfRoleInput { panel, request };
        Reaction { user, input }
    }

    fn started(turn: &Turn) -> (u64, String, bool) {
        let Selection::Reaction { option_key, remove } = &turn.reaction.input.request.selection
        else {
            unreachable!("only reactions are queued");
        };
        (turn.reaction.user, option_key.clone(), *remove)
    }

    #[test]
    fn a_waiting_member_does_not_hold_up_another() {
        let slots = UserSlots::default();
        let mut queue = ReactionQueue::default();
        for role in 0..5 {
            assert!(queue.push(reaction(1, role, false, false)).is_none());
        }
        assert!(queue.push(reaction(2, 0, false, false)).is_none());
        let turns: Vec<_> = std::iter::from_fn(|| queue.start_next(&slots)).collect();
        let users: Vec<_> = turns.iter().map(|turn| turn.reaction.user).collect();
        assert_eq!(users, [1, 1, 2]);
        assert!(slots.acquire(1).is_some(), "one slot is left for a button");
        drop(turns);
        let rest: Vec<_> = std::iter::from_fn(|| queue.start_next(&slots)).collect();
        assert_eq!(rest.len(), RUNNING_PER_MEMBER);
        drop(rest);
        assert!(queue.start_next(&slots).is_some());
        assert!(queue.is_empty());
    }

    #[test]
    fn a_button_press_in_progress_uses_the_same_member_slots() {
        let slots = UserSlots::default();
        let presses: Vec<_> = (0..PER_USER_IN_FLIGHT)
            .map(|_| slots.acquire(1).expect("free slot"))
            .collect();
        let mut queue = ReactionQueue::default();
        assert!(queue.push(reaction(1, 0, false, false)).is_none());
        assert!(queue.start_next(&slots).is_none());
        assert!(!queue.is_empty());
        drop(presses);
        assert!(queue.start_next(&slots).is_some());
    }

    #[test]
    fn actions_on_one_role_or_one_single_choice_panel_run_in_order() {
        for (exclusive, second_role, together) in [
            (false, 0, false),
            (false, 1, true),
            (true, 0, false),
            (true, 1, false),
        ] {
            let slots = UserSlots::default();
            let mut queue = ReactionQueue::default();
            assert!(queue.push(reaction(1, 0, false, exclusive)).is_none());
            assert!(queue
                .push(reaction(1, second_role, true, exclusive))
                .is_none());
            let first = queue.start_next(&slots).expect("first action");
            assert_eq!(started(&first), (1, "0".into(), false));
            let second = queue.start_next(&slots);
            assert_eq!(second.is_some(), together, "{exclusive} {second_role}");
            drop(first);
            let second = second.or_else(|| queue.start_next(&slots));
            let second = second.expect("second action");
            assert_eq!(started(&second), (1, second_role.to_string(), true));
        }
    }

    #[test]
    fn a_full_queue_refuses_a_new_role_but_keeps_the_last_action_on_a_waiting_one() {
        let mut queue = ReactionQueue::default();
        for role in 0..WAITING_PER_MEMBER {
            assert!(queue.push(reaction(1, role, false, false)).is_none());
        }
        let extra = queue.push(reaction(1, WAITING_PER_MEMBER, false, false));
        assert_eq!(
            extra.and_then(|r| r.role().map(str::to_owned)),
            Some(format!("role-{WAITING_PER_MEMBER}"))
        );
        let replaced = queue.push(reaction(1, 4, true, false)).expect("older pick");
        assert_eq!(replaced.role(), Some("role-4"));
        assert_eq!(queue.waiting.len(), WAITING_PER_MEMBER);
        assert!(queue.push(reaction(2, 0, false, false)).is_none());

        let slots = UserSlots::default();
        let mut fourth = Vec::new();
        while let Some(turn) = queue.start_next(&slots) {
            let (user, role, remove) = started(&turn);
            if user == 1 && role == "4" {
                fourth.push(remove);
            }
        }
        assert_eq!(fourth, [true], "only the removal of role 4 runs");
    }

    #[test]
    fn waiting_reactions_have_a_total_limit() {
        let mut queue = ReactionQueue::default();
        for user in 0..WAITING_TOTAL as u64 {
            assert!(queue.push(reaction(user, 0, false, false)).is_none());
        }
        assert!(queue.push(reaction(9_999, 0, false, false)).is_some());
        assert_eq!(queue.waiting.len(), WAITING_TOTAL);
    }
}
