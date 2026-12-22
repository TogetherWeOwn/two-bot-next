//! Shared setup for the issue #3462 regression properties.

use proptest::test_runner::{Config, RngAlgorithm, RngSeed};

/// Same inputs on every run. `HISTORY_3462_SEED` picks another input set to measure variation.
#[must_use]
pub fn config(cases: u32) -> Config {
    let seed = std::env::var("HISTORY_3462_SEED").map_or(3462, |seed| {
        seed.parse().expect("HISTORY_3462_SEED is a u64")
    });
    Config {
        cases,
        failure_persistence: None,
        rng_algorithm: RngAlgorithm::ChaCha,
        rng_seed: RngSeed::Fixed(seed),
        ..Config::default()
    }
}
