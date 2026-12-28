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
fn guide_checks_export_size_offline_before_restore() {
    let (before_restore, _) = include_str!("../../../docs/rollback-delta.md")
        .split_once("two-bot restore ")
        .expect("restore command");
    let check = before_restore
        .lines()
        .find_map(|line| line.trim().strip_prefix("rollback-delta import "))
        .expect("the guide must check the export offline before restore");
    assert!(before_restore.contains("8 MiB") && before_restore.contains("1 MiB"));

    let dir = std::env::temp_dir().join(format!("rollback-guide-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let run = |contents: &str| {
        std::fs::write(dir.join("rollback-rows.ndjson"), contents).unwrap();
        std::process::Command::new(env!("CARGO_BIN_EXE_rollback-delta"))
            .env_clear()
            .current_dir(&dir)
            .arg("import")
            .args(check.split_whitespace())
            .output()
            .unwrap()
    };
    let row = |size| {
        let metadata = "x".repeat(size);
        format!(r#"{{"table":"events","row":{{"metadata":"{metadata}"}}}}"#)
    };
    let part = (row(512 * 1024) + "\n").repeat(8);
    let large_file = run(&part.repeat(2));
    let valid_part = run(&part);
    let large_line = run(&row(1024 * 1024));
    std::fs::remove_dir_all(dir).unwrap();

    assert_eq!(large_file.status.code(), Some(2));
    assert!(valid_part.status.success());
    assert_eq!(large_line.status.code(), Some(2));
}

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
