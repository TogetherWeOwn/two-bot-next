#![cfg(test)]
use super::*;
use std::collections::HashMap;
use two_bot_core::{backup::guild_config::TWO_STAGING_GUILD_ID, Secret};
const CA: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/event_write_cutoff/fixtures/recorder-ca.der"
);
const SIGNING: &str = "rehearsal:synthetic-efefefefefefefefefefefefefefefefefefefefefefefef";
fn config() -> Config {
    Config {
        discord_token: Some(Secret::new(format!("synthetic-{}", "ab".repeat(24)))),
        database_url: Some(Secret::new(format!(
            "postgres://postgres:synthetic-{}@127.0.0.1:5432/event_cutoff?sslmode=disable",
            "cd".repeat(24)
        ))),
        listen_addr: "127.0.0.1:8080".into(),
        guild_id: Some(TWO_STAGING_GUILD_ID.parse().unwrap()),
    }
}

fn receiver(bind: String) -> InternalActionConfig {
    let channel = "ann:111111111111111114";
    InternalActionConfig::from_map(&HashMap::from([
        ("TWO_INTERNAL_ACTIONS".into(), "1".into()),
        ("TWO_INTERNAL_BIND".into(), bind),
        ("TWO_INTERNAL_KEYS".into(), SIGNING.into()),
        ("TWO_INTERNAL_CALLERS".into(), "rehearsal:fixture".into()),
        ("TWO_INTERNAL_CHANNEL_KEYS".into(), channel.into()),
    ]))
    .unwrap()
    .unwrap()
}
#[test]
fn fixture_rejects_external_network_and_non_fixture_database() {
    let lo = "header\nheader\nlo: 0\n";
    let status = "CapPrm:\t0000000000000000\nCapEff:\t0000000000000000\n\
                  CapBnd:\t0000000000000000\nCapAmb:\t0000000000000000\nNoNewPrivs:\t1";
    assert!(isolated(lo, status));
    assert!(!isolated(&format!("{lo}eth0: 0\n"), status));
    assert!(!isolated(lo, &status.replace("0000\n", "0001\n")));
    let mut cfg = config();
    let root = Path::new(CA);
    let bind = receiver("127.0.0.1:8091".into());
    let url = cfg.database_url.as_ref().unwrap().expose();
    cfg.database_url = Some(Secret::new(format!("{url}&host=192.0.2.1")));
    let error = prepare_fixture(&cfg, &bind, SIGNING, [], root).err();
    assert_eq!(error, Some("rehearsal_database_invalid"));
}
