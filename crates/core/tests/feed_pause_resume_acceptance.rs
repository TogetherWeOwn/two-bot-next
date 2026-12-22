//! Protected discovery contract for the feed pause/resume lifecycle.
//! Missing lifecycle commands and hidden paused state must fail behaviorally.

use two_bot_core::announcement_commands;

#[test]
fn lifecycle_registration_requires_the_same_guild_management_authority_and_stable_id() {
    let definitions = announcement_commands();
    let remove = definitions
        .iter()
        .find(|d| d.name == "feed-remove")
        .unwrap();
    for name in ["feed-pause", "feed-resume"] {
        let command = definitions
            .iter()
            .find(|d| d.name == name)
            .unwrap_or_else(|| panic!("missing guild-admin lifecycle command {name}"));
        assert_eq!(command.default_member_permissions.as_deref(), Some("32"));
        assert_eq!(
            command.default_member_permissions,
            remove.default_member_permissions
        );
        assert!(!command.dm_permission, "lifecycle mutation is guild-only");
        assert_eq!(
            command.options.len(),
            1,
            "reuse a stable relay ID, not a URL or operator flag"
        );
        let id = &command.options[0];
        assert_eq!(id.name, "id");
        assert_eq!(id.kind, 3, "stable IDs are strings");
        assert_eq!(id.required, Some(true));
        assert!(!command.description.trim().is_empty());
    }
}
