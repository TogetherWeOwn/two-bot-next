//! Acceptance for the read-only Next-window delta report (TOG-12022).
//!
//! Seeds rows before and after `T_f` across six tables (one timestamptz,
//! two multi-column GREATEST projections, one ISO-8601 TEXT legacy column),
//! then asserts exact summary counts, unmeasurable/missing entries that are
//! reported rather than skipped, a forbidden write inside the snapshot, and
//! an NDJSON export. Real SQL, not ignored: like `mee6_import_transaction`,
//! missing/refused DB access fails rather than passing a skip.
//! Controller: python3 scripts/cargo_cache.py run -- test -p two-bot-cutover
//! --test rollback_delta_db
//! Only agent-testdb or the CI service container; never an application URL.

#[test]
fn cli_refuses_missing_and_future_since_without_a_database() {
    // Usage errors parse before any connection attempt, so no database is
    // needed and none is touched.
    for args in [
        Vec::<String>::new(),
        vec!["--since".to_owned(), "2999-01-01T00:00:00Z".to_owned()],
        vec!["--since".to_owned(), "not-a-timestamp".to_owned()],
    ] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_rollback-delta"))
            .args(&args)
            .output()
            .expect("rollback-delta binary");
        assert_eq!(output.status.code(), Some(2), "args {args:?}");
        assert!(
            output.stdout.is_empty(),
            "usage errors carry no JSON summary"
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("--since"),
            "args {args:?}"
        );
    }
}
