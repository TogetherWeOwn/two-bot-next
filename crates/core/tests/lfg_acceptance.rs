//! LFG reserved leave-action role-key refusal acceptance (TOG-12869).
//!
//! Pins parity section 13 gap (legacy 8b5d1e1, #414): LFG role keys must not
//! collide with the reserved leave action (`LFG_LEAVE_VALUE = "__leave__"`).
//! All assertions go through the public `two_bot_core::lfg` API only.
//! Pure offline: no DB, REST, router, timers, or feature flags. Runtime wiring
//! (commands/selects, defer-before-I/O) stays on TOG-10260.

use two_bot_core::lfg::{self, parse_role_spec, RoleSpecError};

#[test]
fn parse_role_spec_refuses_exact_reserved_key() {
    assert_eq!(
        parse_role_spec("__leave__:Leave:1"),
        Err(RoleSpecError::ReservedKey("__leave__".to_owned()))
    );
    // Reserved key refuses wherever it appears in the spec.
    assert_eq!(
        parse_role_spec("tank:Tank:1,__leave__:Leave:1"),
        Err(RoleSpecError::ReservedKey("__leave__".to_owned()))
    );
}

#[test]
fn reserved_refusal_message_names_the_reservation() {
    let err = parse_role_spec("__leave__:Leave:1").expect_err("must refuse");
    let message = err.to_string();
    // The key renders inert (inspect-escaped): the sentinel's underscores
    // carry backslashes, so pin the escaped bytes, not the raw sentinel.
    assert!(
        message.contains("\\_\\_leave\\_\\_"),
        "message must name the key: {message}"
    );
    assert!(
        message.contains("reserved for leaving the group"),
        "message must name the reservation: {message}"
    );
}

#[test]
fn preview_core_contract_bounds_utf16_and_refuses_invalid_future_times_and_roles() {
    assert!(lfg::validate_title(&"😀".repeat(50)).is_ok());
    assert_eq!(
        lfg::validate_title(&"😀".repeat(51)),
        Err(lfg::TitleError::BadTitle)
    );
    assert_eq!(lfg::validate_title("   "), Err(lfg::TitleError::BadTitle));
    let now = 4_092_840_000_000;
    assert_eq!(
        lfg::normalize_starts_at("2099-09-11T20:00:00Z", now),
        Err(lfg::StartsAtError::NotFuture)
    );
    assert_eq!(
        lfg::normalize_starts_at("2000-01-01T00:00:00Z", now),
        Err(lfg::StartsAtError::NotFuture)
    );
    assert_eq!(
        lfg::normalize_starts_at("invalid @everyone", now),
        Err(lfg::StartsAtError::NotIso8601)
    );
    assert_eq!(
        lfg::normalize_starts_at("2099-09-11T20:00:00.001Z", now).unwrap(),
        "2099-09-11T20:00:00.001Z"
    );
    for (input, error) in [
        (
            "TANK:Tank:2, tank :Other:1".into(),
            RoleSpecError::DuplicateKey("tank".into()),
        ),
        ("tank:Tank:0".into(), RoleSpecError::BadSlots),
        ("tank:Tank:100".into(), RoleSpecError::BadSlots),
        ("tank::1".into(), RoleSpecError::BadLabel),
        (
            format!("tank:{}:1", "😀".repeat(41)),
            RoleSpecError::BadLabel,
        ),
        (
            "__leave__:Leave:1".into(),
            RoleSpecError::ReservedKey("__leave__".into()),
        ),
        ("x".repeat(2340), RoleSpecError::TooLong),
    ] {
        assert_eq!(parse_role_spec(&input), Err(error), "input: {input}");
    }
    let largest = (0..20)
        .map(|n| format!("{n:032}:{}:99", "😀".repeat(40)))
        .collect::<Vec<_>>()
        .join(",");
    assert_eq!(largest.encode_utf16().count(), 2339);
    assert_eq!(parse_role_spec(&largest).unwrap().len(), 20);
    assert_eq!(
        parse_role_spec(&(largest + " ")),
        Err(RoleSpecError::TooLong)
    );
}
