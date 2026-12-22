//! Fix 8189cc410 (#170): a signed audit reason fits Discord's 512 UTF-16 unit limit.

use proptest::prelude::*;
use two_bot_core::mac::moderation_audit_reason;

const DISCORD_LIMIT: usize = 512;

proptest! {
    #![proptest_config(history_3462::config(256))]

    #[test]
    fn a_signed_reason_fits_and_a_short_one_is_whole(
        secret in "[a-z]{8,32}",
        guild in 1u64..,
        actor in 1u64..,
        key in "[a-z0-9-]{1,40}",
        action in prop::sample::select(vec!["moderation.warn", "moderation.timeout", "moderation.ban"]),
        reason in prop::collection::vec(prop::sample::select(vec!['a', ' ', 'é', '漢', '😀']), 0..=DISCORD_LIMIT),
    ) {
        let reason: String = reason.into_iter().collect();
        let sign = |reason: &str| moderation_audit_reason(
            Some(&secret), &guild.to_string(), &key, action, &actor.to_string(), reason,
        );
        let marker = sign("");
        let signed = sign(&reason);
        prop_assert!(signed.encode_utf16().count() <= DISCORD_LIMIT);
        prop_assert!(signed.starts_with(&marker));
        if marker.encode_utf16().count() + reason.encode_utf16().count() <= DISCORD_LIMIT {
            prop_assert_eq!(&signed[marker.len()..], reason.as_str());
        }
    }
}
