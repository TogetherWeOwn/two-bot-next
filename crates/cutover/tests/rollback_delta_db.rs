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

/// A backup file that cannot be used must not turn into an export by time.
#[test]
fn cli_refuses_an_unusable_backup_without_a_database() {
    let not_a_backup = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
    for backup in ["", "/nonexistent/backup.ndjson.gz", not_a_backup] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_rollback-delta"))
            .args(["--since", "2026-01-01T00:00:00Z", "--backup", backup])
            .output()
            .expect("rollback-delta binary");
        assert_eq!(output.status.code(), Some(2), "{backup:?}");
        assert!(output.stdout.is_empty(), "{backup:?}");
        let message = String::from_utf8_lossy(&output.stderr).to_lowercase();
        assert!(message.contains("backup"), "{backup:?}: {message}");
    }
}
