//! Hermetic child-process proofs: replacement validation precedes DB setup.
use std::process::{Command, Output};

const GUILD: &str = "90000000000000001";
const ROLE: &str = "90000000000000002";

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_levels-role-rewards"))
        .args(args)
        .env_clear()
        .output()
        .expect("run reward CLI")
}

#[test]
fn live_guild_refusal_still_precedes_reward_and_database_validation() {
    let output = run(&["--guild", two_bot_cutover::LIVE_GUILD_ID, "--set", "bad"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr.contains("Refusing live guild"));
    assert!(!stderr.contains("TWO_DATABASE_URL"));
    assert!(!stderr.contains("Usage:"));
    let output = run(&["--guild", GUILD, "--set", &format!("1:{ROLE}")]);
    assert!(String::from_utf8_lossy(&output.stderr).contains("TWO_DATABASE_URL is required"));
}
