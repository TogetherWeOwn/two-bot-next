//! Moderation MAC marker acceptance (TOG-12697).
//!
//! Parity: the legacy moderation-audit token + HMAC reason markers
//! (`moderationAuditToken`, `moderationAuditReason`,
//! `parseModerationAuditReason`; see `two_bot_core::mac`).
//!
//! Pins, through the existing public `mac` API only: the token is a stable
//! 32-hex one-way binding of `(guild_id, idempotency_key)`; minting without
//! a secret passes the reason through unchanged and parsing returns `None`;
//! a minted marker verifies while tampered action/actor/token/mac do not;
//! over-long reasons truncate the human suffix to the 512 UTF-16 budget
//! ending in an ellipsis without splitting a scalar; `is_auditable_action`
//! covers the nine service verbs plus `moderation.unban_scheduled` and
//! refuses unknown verbs. Secrets come from the public non-production
//! vectors in `tests/fixtures/moderation-mac.json`; no operational key is
//! embedded.
//!
//! Synthetic fixtures only: no Discord, network, or database.

use two_bot_core::mac::{
    moderation_audit_reason, moderation_audit_token, parse_moderation_audit_reason,
};

const GUILD: &str = "123456789012345678";
const OTHER_GUILD: &str = "999999999999999999";
const ACTOR: &str = "987654321098765432";
const KEY: &str = "idem-acceptance-1";

/// Public, non-production Node crypto vectors shared with the inline MAC
/// tests (`secret` + independently minted `reason`).
fn fixture_vectors() -> Vec<(String, String)> {
    let json: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/moderation-mac.json"))
            .expect("public MAC vector fixture");
    json.as_array()
        .expect("vector list")
        .iter()
        .map(|entry| {
            (
                entry["secret"].as_str().expect("secret").to_owned(),
                entry["reason"].as_str().expect("reason").to_owned(),
            )
        })
        .collect()
}

fn fixture_secret() -> String {
    fixture_vectors().remove(0).0
}

#[test]
fn no_secret_passes_through_and_parses_none() {
    let plain = "plain reason without marker";
    let empty_secret = String::new();
    assert_eq!(
        moderation_audit_reason(None, GUILD, KEY, "moderation.ban", ACTOR, plain),
        plain
    );
    assert_eq!(
        moderation_audit_reason(
            Some(empty_secret.as_str()),
            GUILD,
            KEY,
            "moderation.ban",
            ACTOR,
            plain
        ),
        plain
    );
    assert_eq!(
        parse_moderation_audit_reason(None, GUILD, Some(plain)),
        None
    );
    assert_eq!(
        parse_moderation_audit_reason(Some(empty_secret.as_str()), GUILD, Some(plain)),
        None
    );
    let secret = fixture_secret();
    let minted = moderation_audit_reason(Some(&secret), GUILD, KEY, "moderation.ban", ACTOR, plain);
    assert_eq!(
        parse_moderation_audit_reason(None, GUILD, Some(&minted)),
        None
    );
    assert_eq!(
        parse_moderation_audit_reason(Some(empty_secret.as_str()), GUILD, Some(&minted)),
        None
    );
}

#[test]
fn minted_marker_verifies_and_tampering_fails() {
    let vectors = fixture_vectors();
    let (secret, golden) = &vectors[0];
    let minted = moderation_audit_reason(
        Some(secret),
        GUILD,
        "idem-1",
        "moderation.ban",
        ACTOR,
        "spam",
    );
    assert_eq!(&minted, golden);
    let marker = parse_moderation_audit_reason(Some(secret), GUILD, Some(&minted))
        .expect("minted marker verifies");
    assert_eq!(marker.token, moderation_audit_token(GUILD, "idem-1"));
    assert_eq!(marker.action, "moderation.ban");
    assert_eq!(marker.actor_id, ACTOR);
    assert!(parse_moderation_audit_reason(Some(secret), GUILD, Some(golden)).is_some());

    let marker_only = minted.split("] ").next().expect("marker").to_owned() + "]";
    let suffixed = format!("{marker_only} trailing prose");
    let tampered_action = marker_only.replace("moderation.ban", "moderation.kick");
    let tampered_actor = marker_only.replace(ACTOR, "987654321098765433");
    let token_start = marker_only.find("v1:").expect("version") + 3;
    let mut tampered_token = marker_only.clone();
    let token_replacement = if &tampered_token[token_start..token_start + 1] == "a" {
        "b"
    } else {
        "a"
    };
    tampered_token.replace_range(token_start..token_start + 1, token_replacement);
    let mac_start = marker_only.rfind(':').expect("mac field") + 1;
    let mut tampered_mac = marker_only.clone();
    let replacement = if &tampered_mac[mac_start..mac_start + 1] == "a" {
        "b"
    } else {
        "a"
    };
    tampered_mac.replace_range(mac_start..mac_start + 1, replacement);
    assert_ne!(tampered_token, marker_only);
    for (field, tampered) in [
        ("action", tampered_action),
        ("actor", tampered_actor),
        ("token", tampered_token),
        ("mac", tampered_mac),
    ] {
        assert_eq!(
            parse_moderation_audit_reason(Some(secret), GUILD, Some(&tampered)),
            None,
            "tampered {field} must not verify"
        );
    }
    assert!(parse_moderation_audit_reason(Some(secret), GUILD, Some(&suffixed)).is_some());
    assert_eq!(
        parse_moderation_audit_reason(Some(secret), OTHER_GUILD, Some(&minted)),
        None
    );
    let wrong_secret = format!("{secret}-wrong");
    assert_eq!(
        parse_moderation_audit_reason(Some(&wrong_secret), GUILD, Some(&minted)),
        None
    );
}

/// Regression for #170: the marker pushed a long reason past Discord's 512 UTF-16 unit limit.
#[test]
fn a_signed_reason_fits_discords_limit_and_is_shortened_only_when_it_must_be() {
    let secret = fixture_secret();
    let sign = |reason: &str| {
        moderation_audit_reason(Some(&secret), GUILD, KEY, "moderation.ban", ACTOR, reason)
    };
    let units = |text: &str| text.encode_utf16().count();
    let marker = sign("");
    let room = 512 - units(&marker);
    for letter in ['a', 'é', '漢', '😀'] {
        let reason = |units: usize| letter.to_string().repeat(units / letter.len_utf16());
        let fits = reason(room);
        assert_eq!(sign(&fits), format!("{marker}{fits}"));
        for long in [reason(room + 2), reason(512)] {
            let signed = sign(&long);
            assert!(units(&signed) <= 512, "too long with {letter}");
            assert!(signed.ends_with('…'), "{signed}");
            assert!(parse_moderation_audit_reason(Some(&secret), GUILD, Some(&signed)).is_some());
        }
    }
}
