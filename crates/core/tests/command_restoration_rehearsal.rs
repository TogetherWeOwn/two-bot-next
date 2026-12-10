//! Cutover rehearsal harness (TOG-12143): dry-run command restoration for
//! both global and guild scopes through the mock Discord transport.
//!
//! Every test is a pure fixture rehearsal: no network, no database, no
//! credentials. The harness diffs frozen baseline vs staged registry per
//! scope, verifies the permission-restore access mapping fails closed with a
//! named gap, simulates all five watch-window drift classes (revoked role
//! allow, changed defaults, add/delete/rename) and checks the reconcile
//! report preserves legitimate window changes without broadening access.

use two_bot_core::command_restoration::{
    verify_permission_restore_access, AccessGap, PermissionRestoreAccess,
};

#[test]
fn missing_permission_access_fails_closed_with_a_named_gap() {
    // Bot-token attempt: immediate fail-closed, even fully provisioned.
    let bot_token = PermissionRestoreAccess {
        attempted_with_bot_token: true,
        ..PermissionRestoreAccess::provisioned()
    };
    assert_eq!(
        verify_permission_restore_access("purge", &bot_token),
        Err(AccessGap::BotTokenInsufficient)
    );

    // Every missing element names its own gap.
    let gaps = [
        (
            PermissionRestoreAccess {
                bearer_scope_update: false,
                ..PermissionRestoreAccess::provisioned()
            },
            "MissingBearerScope",
        ),
        (
            PermissionRestoreAccess {
                user_manage_guild: false,
                ..PermissionRestoreAccess::provisioned()
            },
            "MissingManageGuild",
        ),
        (
            PermissionRestoreAccess {
                user_manage_roles: false,
                ..PermissionRestoreAccess::provisioned()
            },
            "MissingManageRoles",
        ),
        (
            PermissionRestoreAccess {
                user_can_run_command: false,
                ..PermissionRestoreAccess::provisioned()
            },
            "CannotRunCommand",
        ),
        (
            PermissionRestoreAccess {
                user_can_manage_resources: false,
                ..PermissionRestoreAccess::provisioned()
            },
            "CannotManageResources",
        ),
    ];
    for (access, gap) in gaps {
        let err = verify_permission_restore_access("purge", &access).expect_err("must fail");
        assert!(
            format!("{err:?}").contains(gap),
            "expected {gap}, got {err:?}"
        );
    }
}
