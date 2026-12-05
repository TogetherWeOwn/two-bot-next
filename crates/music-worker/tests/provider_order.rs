//! The aws-lc-rs provider must exist before Twilight's TLS connector is built.
//!
//! Its own test binary, so no earlier test can have installed a provider.

use rustls::crypto::{aws_lc_rs, CryptoProvider};
use rustls::NamedGroup;
use two_bot_core::Secret;

#[tokio::test]
async fn shard_config_installs_aws_lc_rs_before_building_the_connector() {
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
