//! Hostile-input regression for `parse_self_role_custom_id`.
//!
//! Member-controlled interaction payloads reach the parser unwrapped, so
//! arbitrary strings must never panic or hang, anything outside the
//! `two:self-role:` namespace must return `None`, and over-long or
//! multi-colon inputs stay rejected per `valid_key`. Pure offline cases
//! only: no Discord, network, database, or handler wiring.

use two_bot_core::self_roles::parse_self_role_custom_id;

#[test]
fn outside_namespace_returns_none() {
    for bad in [
        "",
        "other:games:chess",
        "two:self-role",
        "TWO:SELF-ROLE:games",
        " two:self-role:games",
        "two:lfg:abc123",
        "two:voice:kick-yes:99",
        "two:self-roleXgames",
        "two:self-role :games",
        "\u{200b}two:self-role:games",
    ] {
        assert_eq!(parse_self_role_custom_id(bad), None, "{bad:?}");
    }
}

#[test]
fn hostile_battery_never_panics_and_only_valid_parses() {
    let hostile = [
        "",
        "\u{0}",
        "\n",
        ":",
        "::",
        ":::",
        "two:self-role:\u{0}",
        "two:self-role:games\u{0}:chess",
        "two:self-role:games:chess\u{0}",
        "two:self-role:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "two:self-role:a:b:c:d:e:f:g",
        "two:self-role:games::",
        "TWO:SELF-ROLE:GAMES:CHESS",
        "two:self-role:games:chess ",
        " two:self-role:games:chess",
        "two:self-role:games:chess\nmore",
        "two:self-role:\u{1f600}",
        "two:self-role:games:\u{1f600}",
        "<:chess:666666666666666666>",
        "two:self-role:games:chess\x7f",
        "two:self-role:UPPER:lower",
    ];
    for input in hostile {
        // Every hostile fixture is outside the panel namespace or violates
        // `valid_key`: rejection (`None`) is the only acceptable outcome.
        // The call itself is the no-panic proof.
        assert_eq!(parse_self_role_custom_id(input), None, "{input:?}");
    }
    // Determinism: hostile inputs parse the same way twice.
    for input in [
        "two:self-role:games:chess",
        "two:self-role:a:b:c",
        "\u{0}\u{0}\u{0}",
    ] {
        assert_eq!(
            parse_self_role_custom_id(input),
            parse_self_role_custom_id(input),
            "{input:?}"
        );
    }
}
