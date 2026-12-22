
/// `run.sh` appends this to a byte-for-byte copy of `crates/music-core/src/lease.rs`. Each proof
/// starts from any state at any time, so it covers every history, not only short ones.
#[cfg(kani)]
mod proofs {
    use super::*;

    fn session() -> Session {
        Session {
            guild: kani::any(),
            identity: kani::any(),
            channel: kani::any(),
            epoch: kani::any(),
        }
    }

    fn lease() -> Lease {
        Lease {
            session: session(),
            expiry: kani::any(),
        }
    }

    #[kani::proof]
    fn voice_lease_gives_a_new_session_only_when_free() {
        let mut lease = lease();
        let (before, held) = (lease.session, lease.expiry);
        let given = lease.assign(kani::any(), kani::any());
        if let Some(given) = given {
            if held.is_none() {
                assert!(given.epoch > before.epoch);
            } else {
                assert!(given == before && lease.expiry == held);
            }
        } else {
            assert!(lease.session == before && lease.expiry == held);
        }
        kani::cover!(given.is_some() && held.is_none());
        kani::cover!(given.is_some() && held.is_some());
    }

    #[kani::proof]
    fn voice_lease_ignores_every_old_session() {
        let mut lease = lease();
        let old = session();
        kani::assume(old != lease.session);
        let (before, held) = (lease.session, lease.expiry);
        assert!(lease.renew(old, kani::any()).is_none());
        assert!(!lease.begin_stop(old) && !lease.confirm_exit(old));
        assert!(lease.session == before && lease.expiry == held);
    }

    #[kani::proof]
    fn voice_lease_stays_taken_until_the_exit_is_confirmed() {
        let mut lease = lease();
        let current = lease.session;
        if lease.expiry != Some(None) {
            assert!(!lease.confirm_exit(current));
        }
        kani::assume(lease.begin_stop(current));
        assert!(lease.assign(kani::any(), kani::any()).is_none());
        assert!(lease.renew(current, kani::any()).is_none());
        assert!(lease.confirm_exit(current));
        let now = kani::any();
        kani::assume(now < u64::MAX - 90_000 && current.epoch < u64::MAX);
        assert!(lease.assign(kani::any(), now).is_some());
    }
}
