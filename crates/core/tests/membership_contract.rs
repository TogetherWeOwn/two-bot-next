#[path = "support/membership_contract.rs"]
mod contract;

use two_bot_core::MemStore;

#[test]
fn every_chronology_and_precision_permutation_and_prefix() {
    contract::permutations_contract(&MemStore::new);
}
#[test]
fn replay_preserves_identity_attribution_metadata_and_presence() {
    contract::replay(&MemStore::new);
}
