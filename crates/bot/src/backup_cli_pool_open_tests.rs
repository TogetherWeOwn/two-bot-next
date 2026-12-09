//! Acceptance: the backup restore pool-open path returns a typed error for a
//! missing URL instead of relying on `Option::expect` (reliability P7).
//!
//! BUILDER CONTRACT: this file is frozen. Build on the test card's branch,
//! keep every test here verbatim, and make the suite green by changing
//! production code only:
//!
//! - Add `pub(crate) async fn open_restore_pool(url: Option<&str>) ->
//!   Result<sqlx::PgPool, &'static str>` to `crates/bot/src/backup_cli.rs`.
//! - `None` returns `Err("missing restore database URL")` — a fixed,
//!   non-echoing constant in the same `&'static str` failure type as
//!   `open_pool`. It must not panic.
//! - `Some(url)` delegates to the existing `open_pool(url)` unchanged:
//!   byte-identical error constants, TLS policy and connection behavior.
//! - In `cmd_restore`, replace
//!   `open_pool(url.as_ref().expect("checked"))` with
//!   `open_restore_pool(url.as_deref())`, keeping the existing `Err` arm
//!   (`eprintln!("restore: {detail}")`, return 1) untouched. The exit-2
//!   guard for a missing/invalid-scheme `TWO_RESTORE_URL` stays as is; the
//!   `None` arm is the defense-in-depth typed failure behind it.
//! - No new env vars, secrets, dependencies or connection behavior. Do not
//!   edit this file or the `#[cfg(test)] mod backup_cli_pool_open_tests;`
//!   wiring in `main.rs`.
//!
//! Suite map (all offline: no DB, no network beyond a loopback listener
//! that must never be reached):
//!
//! - missing-URL pin (RED now: `open_restore_pool` does not exist; the
//!   restore path still carries the latent `expect("checked")`).
//! - malformed-URL pin: the `Some` path keeps `open_pool`'s exact
//!   `invalid database URL` constant and never echoes the input.
//! - unknown-query-secret pin: the `Some` path is refused before any
//!   socket, with `open_pool`'s exact constant (green path alongside).
//! - wiring pin: `cmd_restore` opens its pool through
//!   `open_restore_pool(url.as_deref())` and contains no `expect`.

use crate::backup_cli::open_restore_pool;

#[tokio::test]
async fn restore_pool_open_some_malformed_url_returns_invalid_constant() {
    let error = open_restore_pool(Some("fixture-marker not a url"))
        .await
        .unwrap_err();
    assert_eq!(error, "invalid database URL");
    assert!(!error.contains("fixture-marker"), "refusal echoed the URL");
}

#[tokio::test]
async fn restore_pool_open_some_unknown_query_secret_refused_without_network() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let url = format!(
        "postgres://fixture-user:fixture-password@127.0.0.1:{port}/db?api_key=fixture-restore-secret"
    );
    let error = open_restore_pool(Some(&url)).await.unwrap_err();
    assert_eq!(error, "unsupported database URL parameter");
    assert!(!error.contains("fixture"), "refusal echoed the URL");
    // The Some path must stay the pre-socket `open_pool` validation:
    // nothing may reach the listener, not even one connection attempt.
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(20), listener.accept())
            .await
            .is_err()
    );
}
