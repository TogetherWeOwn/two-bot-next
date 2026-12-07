//! Protected reply contract: presentation must not turn a rejected key into markup.
//! Expected strings are hand-derived, not computed by an escaping helper.

use two_bot_core::lfg::{parse_role_spec, RoleSpecError};

fn bad_key(key: &str) -> RoleSpecError {
    let error = parse_role_spec(&format!("{key}:Tank:2")).expect_err("invalid key must refuse");
    assert!(matches!(error, RoleSpecError::BadKey(_)), "{error:?}");
    error
}

#[test]
fn rejected_key_cannot_forge_a_new_reply_line() {
    let text = bad_key("bad\nforged\rline").to_string();
    assert_eq!(text, "Invalid LFG role key \"bad forged line\".");
}
