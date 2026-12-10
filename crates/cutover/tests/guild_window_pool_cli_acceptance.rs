//! Protected, offline process-boundary acceptance tests; see the fixture manifest.
//! Invalid inputs must stop before admission/database bootstrap, not silently
//! select defaults, normalize a live-guild alias, or turn a bounded scan unbounded.

use std::process::{Command, Output};
use two_bot_cutover::LIVE_GUILD_ID;

const CAPTURE: &str = env!("CARGO_BIN_EXE_capture");
const MESSAGES: &str = env!("CARGO_BIN_EXE_backfill-messages");
const ENV_GUILD_BINS: [&str; 2] = [CAPTURE, MESSAGES];
const GUILD: &str = "100000000000000001";
const TOKEN: &str = "synthetic-offline-token-never-send";
// Neither SQLx nor the admission authority can open a socket for this scheme.
const POISON_DB: &str = "not-a-database-url-private-sentinel";
const PRIVATE_INPUT: &str = "private-input-sentinel-never-echo";

fn run(bin: &str, args: &[&str], guild: &str, pool: Option<&str>) -> Output {
    let mut command = Command::new(bin);
    command
        .env_clear()
        .env("DISCORD_TOKEN", TOKEN)
        .env("DISCORD_GUILD_ID", guild)
        .env("TWO_DATABASE_URL", POISON_DB)
        .args(args);
    // Preserve coverage instrumentation without inheriting application settings.
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        command.env("LLVM_PROFILE_FILE", profile);
    }
    if let Some(pool) = pool {
        command.env("TWO_DB_POOL_MAX", pool);
    }
    command.output().expect("run the actual cutover binary")
}

fn no_fixture_leak(text: &str) {
    for sentinel in [TOKEN, POISON_DB, PRIVATE_INPUT] {
        assert!(!text.contains(sentinel), "fixture leaked: {text}");
    }
}

fn refusal(output: Output, field: &str) -> String {
    let stderr = String::from_utf8(output.stderr).expect("UTF-8 diagnostic");
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(output.stdout.is_empty(), "refusal published stdout");
    no_fixture_leak(&stderr);
    assert!(stderr.starts_with("input error: "), "{stderr}");
    assert!(stderr.contains(field), "missing field {field}: {stderr}");
    // Pin machine-readable vocabulary, not a builder's choice of code/action.
    let code = stderr
        .split_whitespace()
        .find_map(|word| word.strip_prefix("code="))
        .expect("input refusal needs a stable code= token");
    assert!(
        !code.is_empty()
            && code.len() <= 64
            && code
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')),
        "invalid code vocabulary: {stderr}"
    );
    let next = stderr
        .split_once("next_action=")
        .expect("input refusal needs a next_action=")
        .1
        .trim();
    assert!(!next.is_empty(), "missing corrective action: {stderr}");
    for unexpected in [
        "admission authority",
        "cannot open database",
        "panicked at",
        "TWO_DATABASE_URL is required",
    ] {
        assert!(!stderr.contains(unexpected), "{stderr}");
    }
    stderr
}

fn fixed_refusals(bin: &str, field: &str, cases: impl IntoIterator<Item = Output>) {
    let mut first = None;
    for output in cases {
        let message = refusal(output, field);
        if let Some(first) = &first {
            assert_eq!(&message, first, "{bin}: refusal depends on raw input");
        } else {
            first = Some(message);
        }
    }
    assert!(first.is_some(), "empty acceptance matrix");
}

#[test]
fn noncanonical_live_guild_aliases_cannot_bypass_the_live_fence() {
    let aliases = [
        format!("+{LIVE_GUILD_ID}"),
        format!("0{LIVE_GUILD_ID}"),
        format!(" {LIVE_GUILD_ID}"),
        format!("{LIVE_GUILD_ID} "),
    ];
    for bin in ENV_GUILD_BINS {
        fixed_refusals(
            bin,
            "DISCORD_GUILD_ID",
            aliases
                .iter()
                .map(|guild| run(bin, &["--dry-run"], guild, None)),
        );
    }
}

#[test]
fn malformed_since_never_silently_selects_unbounded_history() {
    for equals in [false, true] {
        fixed_refusals(
            MESSAGES,
            "--since",
            [
                "garbage",
                "",
                "2026-02-30T12:00:00Z",
                "2026-10-01T25:00:00Z",
                PRIVATE_INPUT,
            ]
            .map(|value| {
                if equals {
                    run(
                        MESSAGES,
                        &["--dry-run", &format!("--since={value}")],
                        GUILD,
                        None,
                    )
                } else {
                    run(MESSAGES, &["--since", value, "--dry-run"], GUILD, None)
                }
            }),
        );
    }
    refusal(
        run(MESSAGES, &["--dry-run", "--since"], GUILD, None),
        "--since",
    );
}
