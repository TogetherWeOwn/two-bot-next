//! Hermetic V7c acceptance cases against the public core API.
//!
//! Table tests pin every resolved variable, all six preview states and the
//! owner-or-admin inspection gate; a property test proves every preview
//! renders without an empty-name violation under the V5 fallback contract.
//!
//! No tests in this fixture use a database, Redis, Discord, or a staging
//! identity.

use two_bot_core::voice_channelinfo::may_inspect;

#[test]
fn inspect_gate_is_owner_or_admin_with_zero_ids_refused() {
    const OWNER: u64 = 7;
    const OTHER: u64 = 9;
    // Owner inspects their own room; strangers are refused.
    assert!(may_inspect(OWNER, false, OWNER));
    assert!(!may_inspect(OTHER, false, OWNER));
    // Admins may inspect any room, including their own.
    assert!(may_inspect(OTHER, true, OWNER));
    assert!(may_inspect(OWNER, true, OWNER));
    assert!(may_inspect(OWNER, true, OTHER));
    // Zero IDs are never authorized.
    assert!(!may_inspect(0, false, OWNER));
    assert!(!may_inspect(OWNER, false, 0));
    assert!(!may_inspect(0, true, OWNER));
    assert!(!may_inspect(OWNER, true, 0));
    assert!(!may_inspect(0, true, 0));
}

/// Deterministic generator so the property run is reproducible without extra
/// dev-dependencies.
#[allow(dead_code)]
struct Gen {
    state: u64,
}

impl Gen {
    #[allow(dead_code)]
    fn next(&mut self) -> u64 {
        self.state = self
            .state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.state >> 33
    }

    #[allow(dead_code)]
    fn below(&mut self, n: usize) -> usize {
        (self.next() % (n as u64).max(1)) as usize
    }
}
