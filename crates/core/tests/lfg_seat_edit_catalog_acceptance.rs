//! Protected publication/help acceptance for increase-only LFG seat editing.
//! No global command census and no implementation compatibility shim.

#[test]
fn rendered_help_explains_the_role_selector_and_absolute_target_in_the_edit_usage() {
    let defs = two_bot_core::announcement_commands();
    let edit = defs
        .iter()
        .find(|d| d.name == "lfg-edit")
        .expect("edit definition");
    let help = edit.help_detail_text();
    let lower = help.to_lowercase();
    assert!(lower.contains("/lfg-edit"));
    for option in ["role", "seats"] {
        let line = lower
            .lines()
            .find(|line| {
                line.contains(option) && (line.contains("optional") || line.contains("required"))
            })
            .unwrap_or_else(|| panic!("rendered edit help has no typed {option} argument: {help}"));
        assert!(
            line.contains("optional"),
            "seat options cannot make metadata editing require a role: {help}"
        );
    }
    assert!(
        lower.contains("99"),
        "member-visible help must expose the capacity ceiling: {help}"
    );
    assert!(
        lower.contains("absolute") || lower.contains("total") || lower.contains("target"),
        "make clear that seats is not an increment: {help}"
    );
    assert!(help.encode_utf16().count() <= 6000);
}
