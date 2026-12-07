//! `gateway::config` leaves the aws-lc-rs provider installed, hybrid group first.
//!
//! Its own test binary, so no earlier test can have installed a provider. With
//! one compiled provider rustls would also self-install it, so this pins the
//! contract and the PQC group order, not the call order by itself.

use rustls::crypto::{aws_lc_rs, CryptoProvider};
use rustls::NamedGroup;
use two_bot_core::Secret;

#[tokio::test]
async fn shard_config_leaves_aws_lc_rs_installed_with_hybrid_first() {
    assert!(
        CryptoProvider::get_default().is_none(),
        "fresh process has no provider"
    );
    let _builder = music_worker::gateway::config(&Secret::new("token".into()));
    let installed = CryptoProvider::get_default().expect("provider installed by config()");
    let groups: Vec<_> = installed.kx_groups.iter().map(|g| g.name()).collect();
    let expected: Vec<_> = aws_lc_rs::default_provider()
        .kx_groups
        .iter()
        .map(|g| g.name())
        .collect();
    assert_eq!(groups, expected);
    assert_eq!(groups.first(), Some(&NamedGroup::X25519MLKEM768));
}
