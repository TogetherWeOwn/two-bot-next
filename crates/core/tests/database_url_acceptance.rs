#![cfg(feature = "db")]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use tracing::Subscriber;
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::Layer;
use two_bot_core::database_tls::{connect_options, TlsPolicy};
use two_bot_core::database_url::validate;

struct EventCount(Arc<AtomicUsize>);

impl<S: Subscriber> Layer<S> for EventCount {
    fn on_event(&self, _: &tracing::Event<'_>, _: Context<'_, S>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

fn count_events<T>(run: impl FnOnce() -> T) -> (T, usize) {
    let count = Arc::new(AtomicUsize::new(0));
    let subscriber = tracing_subscriber::registry().with(EventCount(count.clone()));
    let result = tracing::subscriber::with_default(subscriber, run);
    (result, count.load(Ordering::Relaxed))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Accepted,
    Invalid,
    Unsupported,
    Unexpected,
}

fn validation_outcome(result: Result<(), &'static str>) -> Outcome {
    match result {
        Ok(()) => Outcome::Accepted,
        Err("invalid database URL") => Outcome::Invalid,
        Err("unsupported database URL parameter") => Outcome::Unsupported,
        Err(_) => Outcome::Unexpected,
    }
}

fn connection_outcome(raw: &str) -> Outcome {
    match connect_options(raw, TlsPolicy::Required) {
        Ok(_) => Outcome::Accepted,
        Err("invalid database URL") => Outcome::Invalid,
        Err("unsupported database URL parameter") => Outcome::Unsupported,
        Err(_) => Outcome::Unexpected,
    }
}

fn assert_silent(raw: &str, expected_validation: Outcome, expected_connection: Outcome) {
    let ((validated, connected), events) =
        count_events(|| (validation_outcome(validate(raw)), connection_outcome(raw)));
    assert_eq!(validated, expected_validation);
    assert_eq!(connected, expected_connection);
    assert_eq!(events, 0, "database URL parse emitted a diagnostic");
}

#[test]
fn unsupported_queries_refuse_silently_even_when_driver_values_are_invalid() {
    for key in [
        "api_key",
        "api%5Fkey",
        "api%255Fkey",
        "sslMode",
        "sslmode%00",
        "sslmode+",
        "options[unfinished",
        "options[closed]suffix",
        "%0d%0a",
        "%FF",
        "\u{200b}",
        "",
    ] {
        for suffix in [
            "sslmode=require",
            "sslmode=fixture-invalid",
            "port=fixture-invalid",
        ] {
            let raw = format!(
                "postgres://fixture:fixture-password@database.invalid/db?{suffix}&{key}=fixture-value"
            );
            assert_silent(&raw, Outcome::Unsupported, Outcome::Unsupported);
        }
    }
    let repeated = format!(
        "postgres://fixture:fixture-password@database.invalid/db?{}",
        "channel_binding=fixture-value&api_key=fixture-value&".repeat(1024)
    );
    assert_silent(&repeated, Outcome::Unsupported, Outcome::Unsupported);
}

fn strip_comments_and_strings(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = String::with_capacity(source.len());
    let mut i = 0;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            let mut depth = 1usize;
            while i < bytes.len() && depth > 0 {
                if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    if bytes[i] == b'\n' {
                        out.push('\n');
                    }
                    i += 1;
                }
            }
            out.push(' ');
            continue;
        }
        if (bytes[i] == b'r'
            || (matches!(bytes[i], b'b' | b'c') && i + 1 < bytes.len() && bytes[i + 1] == b'r'))
            && i.checked_sub(1)
                .is_none_or(|prev| !(bytes[prev].is_ascii_alphanumeric() || bytes[prev] == b'_'))
        {
            let mut j = if bytes[i] == b'r' { i + 1 } else { i + 2 };
            let mut hashes = 0usize;
            while j < bytes.len() && bytes[j] == b'#' {
                hashes += 1;
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'"' {
                j += 1;
                while j < bytes.len() {
                    if bytes[j] == b'"'
                        && j + 1 + hashes <= bytes.len()
                        && bytes[j + 1..j + 1 + hashes].iter().all(|&b| b == b'#')
                    {
                        j += 1 + hashes;
                        break;
                    }
                    if bytes[j] == b'\n' {
                        out.push('\n');
                    }
                    j += 1;
                }
                out.push(' ');
                i = j;
                continue;
            }
        }
        if bytes[i] == b'\'' {
            if i + 3 < bytes.len() && bytes[i + 1] == b'\\' {
                let mut j = i + 3;
                while j < bytes.len() && bytes[j] != b'\n' {
                    if bytes[j] == b'\'' {
                        j += 1;
                        break;
                    }
                    j += 1;
                }
                out.push(' ');
                i = j;
                continue;
            }
            if let Some(ch) = source[i + 1..].chars().next() {
                let after = i + 1 + ch.len_utf8();
                if ch != '\n' && ch != '\'' && after < bytes.len() && bytes[after] == b'\'' {
                    out.push(' ');
                    i = after + 1;
                    continue;
                }
            }
            out.push('\'');
            i += 1;
            continue;
        }
        if bytes[i] == b'"' {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                        out.push('\n');
                    }
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    break;
                }
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            out.push(' ');
            continue;
        }
        let ch = source[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn find_raw_pg_url_parses(source: &str) -> Vec<usize> {
    let stripped = strip_comments_and_strings(source);
    let mut hits = Vec::new();
    let mut statement = String::new();
    let mut statement_start_line = 1usize;
    let mut line = 1usize;

    let check_statement = |stmt: &str, start_line: usize, hits: &mut Vec<usize>| {
        let compact: String = stmt.chars().filter(|c| !c.is_whitespace()).collect();
        let has_from_str = compact.contains("PgConnectOptions::from_str")
            || (compact.contains("PgConnectOptions") && compact.contains("FromStr>::from_str"))
            || compact.contains("PgConnectOptions::from_url")
            || (compact.contains("PgConnectOptions")
                && compact.contains("ConnectOptions>::from_url"))
            || compact.contains(".parse::<PgConnectOptions>(")
            || compact.contains(".parse::<sqlx::postgres::PgConnectOptions>(")
            || compact.contains(".parse::<sqlx_postgres::PgConnectOptions>(")
            || ((compact.contains(":PgConnectOptions=")
                || compact.contains(":sqlx::postgres::PgConnectOptions=")
                || compact.contains(":sqlx_postgres::PgConnectOptions="))
                && (compact.contains(".parse(") || compact.contains("from_str(")));
        if has_from_str {
            hits.push(start_line);
        }
    };

    for ch in stripped.chars() {
        if statement.trim().is_empty() && !ch.is_whitespace() {
            statement_start_line = line;
        }
        statement.push(ch);
        if ch == ';' || ch == '{' || ch == '}' {
            check_statement(&statement, statement_start_line, &mut hits);
            statement.clear();
        }
        if ch == '\n' {
            line += 1;
        }
    }
    if !statement.trim().is_empty() {
        check_statement(&statement, statement_start_line, &mut hits);
    }
    hits
}

fn collect_rs_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .map(|entry| entry.expect("dir entry").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

#[test]
fn raw_pg_url_parse_detector_catches_bypasses_and_ignores_safe_code() {
    for bypass in [
        "fn f(u: &str) { let _ = PgConnectOptions::from_str(u); }",
        "fn f(u: &str) { let _ = <PgConnectOptions as FromStr>::from_str(u); }",
        "fn f(u: &str) { let _ = u.parse::<PgConnectOptions>(); }",
        "fn f(u: &str) { let _ = u.parse::<sqlx::postgres::PgConnectOptions>(); }",
        "fn f(u: &str) { let opts: PgConnectOptions = u.parse().unwrap(); }",
        "fn f(u: &str) { let opts: sqlx::postgres::PgConnectOptions =\n    u.parse()?; }",
        "fn f(u: &str) { let opts: PgConnectOptions = FromStr::from_str(u).unwrap(); }",
        "fn f(u: &str) { let _ = '\"'; let _ = PgConnectOptions::from_str(u); }",
        "fn f(u: &str) { let _ = ('\\\\', '\"'); let _ = PgConnectOptions::from_str(u); }",
        "fn f(u: &str) { let _ = ('\\'', '\"'); let _ = PgConnectOptions::from_str(u); }",
        "fn f(u: &str) { let _ = cr#\"\\\"PgConnectOptions\"#; let _ = PgConnectOptions::from_str(u); }",
        "fn f(u: &url::Url) { let _ = PgConnectOptions::from_url(u); }",
    ] {
        assert!(
            !find_raw_pg_url_parses(bypass).is_empty(),
            "detector missed raw PgConnectOptions parse: {bypass}"
        );
    }
    for safe in [
        "// PgConnectOptions::from_str(url)\nfn f() {}",
        "/* let opts: PgConnectOptions = url.parse()?; */\nfn f() {}",
        "const DOC: &str = \"PgConnectOptions::from_str(url)\";",
        "const RAW: &str = r#\"url.parse::<PgConnectOptions>()\"#;",
        "fn f(u: &str) { let _ = PgConnectOptions::new().host(\"agent-testdb\"); let _: u64 = u.parse().unwrap(); }",
        "fn f(u: &str) { let _ = two_bot_core::database_tls::connect_options(u, TlsPolicy::Required); }",
    ] {
        assert!(
            find_raw_pg_url_parses(safe).is_empty(),
            "detector falsely rejected safe code: {safe}"
        );
    }
}

#[test]
fn no_raw_pg_connect_options_url_parsing_outside_database_url() {
    let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .expect("crates/core -> repo root");
    let mut files = Vec::new();
    collect_rs_files(&repo_root.join("crates"), &mut files);
    let fuzz_targets = repo_root.join("fuzz/fuzz_targets");
    if fuzz_targets.is_dir() {
        collect_rs_files(&fuzz_targets, &mut files);
    }
    assert!(
        !files.is_empty(),
        "expected workspace Rust files under {}",
        repo_root.display()
    );

    let allowed = repo_root.join("crates/core/src/database_url.rs");
    let mut violations = Vec::new();
    for path in files {
        if path == allowed {
            continue;
        }
        let source = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        for line in find_raw_pg_url_parses(&source) {
            let rel = path.strip_prefix(repo_root).unwrap_or(&path);
            violations.push(format!("{}:{line}", rel.display()));
        }
    }
    assert!(
        violations.is_empty(),
        "raw PgConnectOptions URL parsing bypasses URL validation and TLS enforcement; \
         use two_bot_core::database_tls::connect_options(url, policy) instead:\n{}",
        violations.join("\n")
    );
}
