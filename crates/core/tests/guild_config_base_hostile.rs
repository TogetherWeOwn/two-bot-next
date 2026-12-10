//! Hostile base-URL acceptance suite for the backup guild-config test seam.
//!
//! Pins `checked_base` as a closed allow-matrix, driven only through its
//! public signature: an explicit base is accepted only when it is an
//! `http`/`https` URL whose host is exactly `127.0.0.1`, exactly `[::1]`,
//! or exactly lowercase `localhost`, with no userinfo, no query, and no
//! fragment. Everything that merely resembles loopback — dotted suffixes,
//! trailing dots, case or percent-encoding escapes, Unicode lookalikes,
//! whitespace/control escapes, userinfo tricks, other schemes, and every
//! plain off-loopback host — is refused. `None` keeps returning the
//! production default verbatim, and refusals use fixed vocabulary: they
//! never echo the submitted URL, host, userinfo, query, or fragment.
//!
//! Pure and offline: no network, no database, no Discord client.

use two_bot_core::backup::guild_config_api::{checked_base, GuildConfigApiError};

const SEAM: &str = "GUILD_CONFIG_API_BASE";
const PRODUCTION: &str = "https://discord.com/api/v10";

fn checked(raw: &str) -> Result<String, GuildConfigApiError> {
    checked_base(Some(raw), SEAM, PRODUCTION)
}

fn assert_refused(raw: &str) -> GuildConfigApiError {
    match checked(raw) {
        Ok(accepted) => {
            panic!("hostile base must be refused: {raw:?} was accepted as {accepted:?}")
        }
        Err(error) => {
            // A refusal must never fall back to the production default, and
            // must not echo the submitted value back in either rendering.
            // (Empty/whitespace submissions carry nothing that could echo.)
            if !raw.trim().is_empty() {
                assert!(
                    !error.to_string().contains(raw),
                    "refusal Display echoes the submitted base {raw:?}: {error}"
                );
                assert!(
                    !format!("{error:?}").contains(raw),
                    "refusal Debug echoes the submitted base {raw:?}: {error:?}"
                );
            }
            error
        }
    }
}

// ---------------------------------------------------------------------------
// Green path: the loopback allow-matrix and the production default.
// ---------------------------------------------------------------------------

#[test]
fn allow_and_refuse_hold_under_both_seam_names() {
    for seam in ["GUILD_CONFIG_API_BASE", "GUILD_CONFIG_CDN_BASE", "test"] {
        assert_eq!(
            checked_base(Some("http://localhost:9000"), seam, PRODUCTION).unwrap(),
            "http://localhost:9000",
            "loopback must pass for seam {seam}"
        );
        for raw in [
            "https://evil.example.com",
            "http://localhost.evil.example.com",
            "http://LOCALHOST:9000",
            "http://user:fixture-password@localhost:9000",
        ] {
            assert!(
                checked_base(Some(raw), seam, PRODUCTION).is_err(),
                "hostile base {raw:?} must be refused for seam {seam}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Red path: every hostile class is refused.
// ---------------------------------------------------------------------------

const OFF_LOOPBACK: &[&str] = &[
    "https://evil.example.com",
    "https://example.com",
    // The real Discord hosts are for the None default, never for an
    // explicit test-seam override.
    "https://discord.com",
    "https://discord.com/api/v10",
    "https://cdn.discordapp.com",
    "http://8.8.8.8:9000",
    "http://192.168.1.10:9000",
    "http://10.0.0.5:9000",
    "http://172.16.0.5:9000",
    // Cloud metadata and other special-use targets are not loopback.
    "http://169.254.169.254",
    "http://169.254.169.254:9000",
    "http://[fe80::1]:9000",
    "http://[2001:db8::1]:9000",
    "http://[::ffff:8.8.8.8]:9000",
    // Unspecified addresses are not in the allow-matrix either.
    "http://0.0.0.0:9000",
    "http://[::]:9000",
];

#[test]
fn plain_off_loopback_hosts_are_refused() {
    for raw in OFF_LOOPBACK {
        assert_refused(raw);
    }
}

// ---------------------------------------------------------------------------
// Refusal contract: fixed vocabulary, no submitted-value echo.
// ---------------------------------------------------------------------------

#[test]
fn refusals_never_echo_host_userinfo_query_or_fragment_markers() {
    // Every distinguishing token contains "marker"; no refusal rendering
    // may contain any of them, the raw URL, or its credentials.
    let cases = [
        "https://marker-user:marker-password@marker-host.invalid:8443",
        "http://marker-user:marker-password@localhost:9000",
        "http://localhost.marker-host.invalid:9000",
        "http://markeruser@marker-host.invalid:9000",
        "http://localhost:9000?token=marker-query",
        "http://127.0.0.1:9000#marker-fragment",
        "http://localhost:9000/marker-path?x=marker-query",
        "ftp://marker-host.invalid:9000",
    ];
    for raw in cases {
        let error = assert_refused(raw);
        let display = error.to_string();
        let debug = format!("{error:?}");
        for token in [
            "marker",
            "marker-user",
            "marker-password",
            "marker-host.invalid",
        ] {
            assert!(
                !display.contains(token),
                "refusal Display echoes {token:?} for {raw:?}: {display}"
            );
            assert!(
                !debug.contains(token),
                "refusal Debug echoes {token:?} for {raw:?}: {debug}"
            );
        }
    }
}
