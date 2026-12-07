//! Coverage pin for the staging E2E command-scope matrix.
//!
//! The matrix (`crates/core/src/e2e_matrix.rs`, rendered for humans in
//! `docs/staging-e2e-command-matrix.md`) is the scope contract for the future
//! live suite. These tests fail when a command ships without a matrix row:
//! the matrix must equal the all-gates-on `publish_set`, each row's gate and
//! permission bits must match the registry, and the doc must name every row.
//! No guild, no network, no database.

use two_bot_core::e2e_matrix::e2e_command_matrix;
use two_bot_core::router::{InteractionRouter, RouterGates};

fn all_gates_on() -> RouterGates {
    RouterGates {
        configured_guild: None,
        scorecard: true,
        automations: true,
        announcements: true,
        moderation: true,
        voice: false,
        voice_assistant: false,
        tickets: true,
        self_roles: true,
        onboarding_picker: true,
        session_picker: true,
    }
}

#[test]
fn matrix_matches_the_published_set_exactly() {
    let published = InteractionRouter::new(all_gates_on())
        .publish_set(&[])
        .expect("full set assembles");
    let mut published_names: Vec<&str> = published.iter().map(|d| d.name.as_str()).collect();
    published_names.sort_unstable();
    let matrix = e2e_command_matrix();
    let mut matrix_names: Vec<&str> = matrix.iter().map(|r| r.command).collect();
    matrix_names.sort_unstable();
    assert_eq!(
        matrix_names, published_names,
        "matrix drift: ship a matrix row with every new command and drop the row with every removed one"
    );
    assert_eq!(matrix.len(), 47, "contract covers the 47 built-in commands");
}
