//! Protected publication, authorization and discovery contract for saved-response cloning.
//! The runtime/store behavior lives in the companion Discord integration target.
use two_bot_core::{
    command_permissions::{command_permission, CommandSurface},
    custom_commands::{
        builtin_command_names, reserved_command_names, validate_put_input, CommandError,
        PutCommandInput,
    },
};

#[test]
fn clone_has_live_manage_guild_authority_and_cannot_be_shadowed() {
    let permission = command_permission("command-clone").expect("live runtime authorization row");
    assert_eq!(permission.required_permissions, 32);
    assert_eq!(permission.surface, CommandSurface::BuiltinSlash);
    assert!(builtin_command_names().contains("command-clone"));
    assert!(reserved_command_names().contains("command-clone"));
    assert!(matches!(
        validate_put_input(
            &PutCommandInput {
                name: "command-clone".to_owned(),
                description: "Never shadow management".to_owned(),
                template: "Safe template".to_owned(),
                text_trigger: None,
            },
            &reserved_command_names()
        ),
        Err(CommandError::ReservedName(_))
    ));
}
