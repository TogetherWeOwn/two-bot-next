use std::collections::HashSet;

pub fn can_dj(in_channel: bool, roles: &[u64], dj_role: Option<u64>) -> bool {
    in_channel && dj_role.is_some_and(|role| roles.contains(&role))
}

/// One ballot per playback. Replace it whenever playback changes.
#[derive(Default)]
pub struct SkipVotes {
    voters: HashSet<u64>,
    decided: bool,
}

impl SkipVotes {
    /// Supply the current human occupants of this channel. Zero disables voting.
    pub fn vote(&mut self, member: u64, occupants: &[u64], percent: u8) -> bool {
        if self.decided || !(1..=100).contains(&percent) || !occupants.contains(&member) {
            return false;
        }
        let occupants: HashSet<_> = occupants.iter().copied().collect();
        self.voters.retain(|voter| occupants.contains(voter));
        self.voters.insert(member);
        let needed = (occupants.len() as u128 * u128::from(percent)).div_ceil(100);
        self.decided = self.voters.len() as u128 >= needed;
        self.decided
    }
}
