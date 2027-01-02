#![no_main]

//! Hostile-input hold for database-URL validation and TLS-fenced parsing.
//!
//! `validate` runs before TLS enforcement or SQLx ever sees the URL: SQLx 0.9
//! WARN-logs both key and value for unrecognized query parameters, so an
//! allowlist miss must refuse before the driver parses. `database_tls::connect_options`
//! keeps that order (`validate`, then `enforce`, then the passfile-silenced
//! `FromStr`, then `apply`) and maps every failure to a fixed static message,
//! so connection secrets can never ride error text into logs.

use libfuzzer_sys::fuzz_target;
use two_bot_core::database_tls::{connect_options, enforce, TlsPolicy};
use two_bot_core::database_url::validate;

/// Campaign bound (`-max_len=65536`): one bounded parse per seam per
/// iteration keeps hostile inputs from becoming a hang.
const MAX_INPUT_BYTES: usize = 65536;

/// Fixed vocabulary from `crates/core/src/database_url.rs`.
const INVALID_URL: &str = "invalid database URL";
const UNSUPPORTED_PARAM: &str = "unsupported database URL parameter";

fuzz_target!(|data: &[u8]| {
    if data.len() > MAX_INPUT_BYTES {
        return;
    }
    let Ok(raw) = std::str::from_utf8(data) else {
        return;
    };

    assert_eq!(
        validate("postgres://agent-testdb/db?sslmode=require"),
        Ok(())
    );
    assert_eq!(
        validate("postgres://agent-testdb/db?api_key=fixture-query-secret"),
        Err(UNSUPPORTED_PARAM)
    );
    assert_eq!(validate("not a database url"), Err(INVALID_URL));
    assert_eq!(validate(""), Err(INVALID_URL));
    assert!(connect_options(
        "postgres://agent-testdb/db?sslmode=require",
        TlsPolicy::LocalOnly
    )
    .is_ok());
    assert!(connect_options(
        "postgres://agent-testdb/db?sslmode=require",
        TlsPolicy::Required
    )
    .is_err());

    let validated = validate(raw);
    match validated {
        Ok(()) => {}
        Err(message) => assert!(
            message == INVALID_URL || message == UNSUPPORTED_PARAM,
            "validate escaped a non-fixed error string"
        ),
    }

    for policy in [TlsPolicy::Required, TlsPolicy::LocalOnly] {
        let connected = connect_options(raw, policy);
        let connected_ok = connected.is_ok();
        match validated {
            Err(expected) => {
                let error = connected.expect_err("validate refusal must refuse connect_options");
                assert_eq!(
                    error, expected,
                    "validate refusal must propagate before TLS enforcement or driver parse"
                );
            }
            Ok(()) => match enforce(raw, policy) {
                Err(expected) => {
                    let error = connected.expect_err("TLS refusal must refuse connect_options");
                    assert_eq!(
                        error, expected,
                        "TLS refusal must propagate before driver parse"
                    );
                }
                Ok(()) => match connected {
                    Ok(_) => {}
                    Err(error) => assert_eq!(
                        error, INVALID_URL,
                        "driver-parse failure must stay the fixed invalid-URL message"
                    ),
                },
            },
        }
        assert_eq!(
            connect_options(raw, policy).is_ok(),
            connected_ok,
            "connect_options must parse deterministically"
        );
    }

    assert_eq!(validate(raw), validated);
});
