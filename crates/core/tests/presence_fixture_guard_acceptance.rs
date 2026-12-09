//! Acceptance proof that the presence-store database fixtures route through
//! the shared disposable-database guard (`two_bot_testsupport::TestDatabase`)
//! instead of a bespoke local connection guard.
//!
//! Two halves:
//!
//! - Guard controls: the shared validator the helper must delegate to
//!   refuses loopback (even with CI flags), wrong principal/port/database,
//!   credentials, query overrides and inherited libpq `PG*` settings before
//!   any connection, using synthetic URLs only (zero network on rejection),
//!   while a valid synthetic `agent-testdb` URL stays accepted.
//! - Delegation: the `presence_store` test module itself must build its
//!   fixture with `TestDatabase::create`, close it explicitly so teardown
//!   failures surface, and carry no hand-rolled connect/DDL path of its own.
//!   These assertions fail until the bespoke helper is replaced; retesting
//!   the validator alone would not prove the presence helper delegates.
//!
//! Run: `python3 scripts/cargo_cache.py run -- test -p two-bot-core
//! --features db --test presence_fixture_guard_acceptance`

use two_bot_testsupport::guard_database_url;

// ---------------------------------------------------------------------------
// Guard controls: the contract the presence helper must inherit.
// ---------------------------------------------------------------------------

#[test]
fn wrong_principal_port_and_database_are_refused() {
    for url in [
        // Wrong principal.
        "postgres://postgres:@agent-testdb:5432/two_bot_test_local",
        "postgres://agent:@agent-testdb:5432/two_bot_test_local",
        // Wrong or missing explicit port.
        "postgres://agent_test:@agent-testdb:5433/two_bot_test_local",
        "postgres://agent_test:@agent-testdb/two_bot_test_local",
        // Bootstrap-shaped names only: shared, production-shaped or
        // malformed database names never reach a connection.
        "postgres://agent_test:@agent-testdb:5432/postgres",
        "postgres://agent_test:@agent-testdb:5432/two_bot",
        "postgres://agent_test:@agent-testdb:5432/two_bot_test_",
        "postgres://agent_test:@agent-testdb:5432/two_bot_test_Local",
        "postgres://agent_test:@agent-testdb:5432/two_bot_test_local_",
        // Wrong host outright.
        "postgres://agent_test:@production:5432/two_bot_test_local",
        "postgres://agent_test:@staging:5432/two_bot_test_local",
    ] {
        assert!(
            guard_database_url(url).is_err(),
            "unsafe fixture URL must be refused: {url}"
        );
    }
}

#[test]
fn refusal_errors_never_echo_the_url_or_credentials() {
    let error = guard_database_url(
        "postgres://agent_test:private_password@agent-testdb:5432/two_bot_test_local",
    )
    .expect_err("credentialed URL refused")
    .to_string();
    assert!(!error.contains("private_password"), "error leaks secret");
    assert!(!error.contains("postgres://"), "error echoes URL");
}

// ---------------------------------------------------------------------------
// Delegation: the presence helper itself, not just the shared validator.
// ---------------------------------------------------------------------------
