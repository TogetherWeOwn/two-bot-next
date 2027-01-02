//! Operator-only: repeat after a restore what members asked for since the backup. No
//! gateway, Discord calls, or migrations. Prints totals, never whom they are about.

#![allow(clippy::print_stdout)]

use two_bot_cutover::member_erasure::ErasureMode;
use two_bot_cutover::privacy::restored::{repeat_after_restore, RepeatError, ACTOR_PREFIX};

pub(crate) const USAGE: &str = "\
  two-bot repeat-privacy [--execute]
      After a restore, before the gateway starts: repeat the opt-outs and the
      requested deletions that came after the backup, and keep the latest choices.
      Queue the purge of each server that the previous database no longer keeps.
      Dry run by default: print totals, write nothing.
      Refuses once the gateway has started on the restored database.
      --execute repeats and verifies; requires nonblank TWO_ERASURE_ACTOR (max 120 UTF-8 bytes, no control characters).
      Env: TWO_DATABASE_URL (the restored database) and TWO_PREVIOUS_DATABASE_URL
      (the one in use until the restore; only read). Both required.
      See docs/onboarding-operator-guide.md#restored-databases.
";

const ACTOR_ERROR: &str = "repeat-privacy: --execute requires a nonblank TWO_ERASURE_ACTOR (max 120 UTF-8 bytes, no control characters)";

pub(crate) async fn dispatch(args: &[String]) -> i32 {
    let execute = match args {
        [] => false,
        [arg] if arg == "--execute" => true,
        [arg] if arg == "--help" || arg == "-h" => {
            print!("{USAGE}");
            return 0;
        }
        _ => {
            eprintln!("repeat-privacy: invalid arguments.\n{USAGE}");
            return 2;
        }
    };
    let actor = crate::erasure_cli::actor(128 - ACTOR_PREFIX.len());
    let mode = match actor.as_deref() {
        _ if !execute => ErasureMode::DryRun,
        Some(actor) => ErasureMode::Execute { actor },
        None => {
            eprintln!("{ACTOR_ERROR}");
            return 2;
        }
    };
    let mut databases = Vec::new();
    for name in ["TWO_DATABASE_URL", "TWO_PREVIOUS_DATABASE_URL"] {
        let Ok(url) = std::env::var(name) else {
            eprintln!("repeat-privacy: {name} is required");
            return 1;
        };
        let Ok(db) = two_bot_cutover::connect(&url, 1, true).await else {
            eprintln!("repeat-privacy: connection to {name} failed (details redacted)");
            return 1;
        };
        databases.push(db);
    }
    let result = repeat_after_restore(&databases[0], &databases[1], mode).await;
    for db in databases {
        db.close().await;
    }
    match result {
        Ok(repeated) => {
            println!("opt-outs\t{}", repeated.opt_outs);
            println!("opt-ins\t{}", repeated.opt_ins);
            println!("requested deletions\t{}", repeated.deletions);
            println!("servers to purge\t{}", repeated.servers);
            println!(
                "operator erasures to repeat by hand\t{}",
                repeated.operator_erasures
            );
            if repeated.kept_opt_outs > 0 {
                println!(
                    "opt-outs that stay although the previous database does not have them\t{}",
                    repeated.kept_opt_outs
                );
            }
            println!(
                "{}",
                if execute {
                    "REPEATED AND VERIFIED"
                } else {
                    "DRY RUN: no changes"
                }
            );
            0
        }
        Err(error) => {
            eprintln!("repeat-privacy: {error}. {}", advice(&error));
            1
        }
    }
}

fn advice(error: &RepeatError) -> &'static str {
    match error {
        RepeatError::GatewayRan => {
            "Members may have made later choices there, so do not repeat the earlier ones. \
             See docs/onboarding-operator-guide.md#restored-databases"
        }
        RepeatError::PositionNotReset => {
            "If a gateway has started on it since the restore, do not repeat anything. If \
             none has, first import an empty rollback file, step 2 of \
             docs/onboarding-operator-guide.md#restored-databases"
        }
        _ => "Do not start the gateway on this database",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeat_privacy_actor_limit_and_messages_use_utf8_bytes() {
        let max_len = 128 - ACTOR_PREFIX.len();
        assert_eq!(max_len, 120);
        assert!(USAGE
            .contains("nonblank TWO_ERASURE_ACTOR (max 120 UTF-8 bytes, no control characters)"));
        assert!(ACTOR_ERROR
            .contains("nonblank TWO_ERASURE_ACTOR (max 120 UTF-8 bytes, no control characters)"));
        assert!(!ACTOR_ERROR.contains("characters,"));
        let ok = "é".repeat(60);
        let too_long = "é".repeat(61);
        assert_eq!(ok.len(), 120);
        assert_eq!(too_long.len(), 122);
        assert!(crate::erasure_cli::validate_actor(&ok, max_len));
        assert!(!crate::erasure_cli::validate_actor(&too_long, max_len));
    }
}
