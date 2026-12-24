//! Operator handle for a leaderboard hide a member asked server staff for
//! (`docs/runbook.md`, "Hide a member from leaderboards"). Dry run by default:
//! it prints which hides apply and writes nothing.
//!
//! With `--member` it only ever writes the support hide. A member's Discord,
//! website and analytics choices are theirs to clear.
//!
//! Without it, `--confirm-coverage` records that server staff have checked that
//! every earlier request is on record, and `--withdraw-coverage` takes that back.
//! Both services withhold their boards until coverage is confirmed. Neither
//! option changes a hide.
//!
//! Exit codes: 0 ok (no change counts as ok), 1 database failure,
//! 2 usage or refused target.

#![allow(clippy::print_stdout)]

use two_bot_core::voice_seeding_store::{
    leaderboard_opted_out, set_leaderboard_opt_out, set_support_coverage, support_coverage,
    HideSource,
};
use two_bot_cutover::{
    cli::{open_db, require_guild, require_guild_read, Args},
    privacy::is_opted_out,
};

const USAGE: &str = "Usage: leaderboard-support-hide --guild <ID> --member <ID> (--hide | --clear) [--apply] [--allow-live-guild]\n\
           leaderboard-support-hide --guild <ID> (--confirm-coverage | --withdraw-coverage) [--apply] [--allow-live-guild]\n\
    Dry run by default: prints the current state; writes nothing.\n\
    Env: GUILD_ID (configured guild; --guild must match), TWO_DATABASE_URL.\n\
    Exit codes: 0 ok, 1 database failure, 2 usage or refused target.";

const COVERAGE_WARNING: &str = "The count is not proof, even at zero: it cannot show a request nobody recorded.\n\
    Confirm only after server staff have checked where members asked to be hidden and every request is on record.";

fn headline(apply: bool) -> &'static str {
    if apply {
        "APPLIED"
    } else {
        "DRY RUN (no writes)"
    }
}

fn refuse(message: &str) -> ! {
    eprintln!("leaderboard-support-hide: {message}\n{USAGE}");
    std::process::exit(2);
}

async fn run() -> i32 {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let args = Args::parse(&argv);
    if args.has("help") {
        println!("{USAGE}");
        return 0;
    }
    if !args.positionals.is_empty()
        || args.flags.iter().any(|flag| {
            !matches!(
                flag.as_str(),
                "hide"
                    | "clear"
                    | "confirm-coverage"
                    | "withdraw-coverage"
                    | "apply"
                    | "allow-live-guild"
            )
        })
        || args
            .values
            .keys()
            .any(|key| !matches!(key.as_str(), "guild" | "member"))
        || ["hide", "clear", "confirm-coverage", "withdraw-coverage"]
            .iter()
            .filter(|action| args.has(action))
            .count()
            != 1
        || args.get("member").is_some() != (args.has("hide") || args.has("clear"))
    {
        refuse("unknown or malformed argument");
    }
    let apply = args.has("apply");
    let guild = if apply {
        require_guild(&args, "guild")
    } else {
        require_guild_read(&args, "guild")
    };
    let configured = std::env::var("GUILD_ID").unwrap_or_default();
    let member = args
        .get("member")
        .map(two_bot_core::internal_actions::canonical_snowflake_id);
    let (Ok(guild), None | Some(Some(_))) = (guild.parse::<u64>(), member) else {
        refuse("--guild and --member must be Discord IDs");
    };
    if configured.trim().parse::<u64>().ok() != Some(guild) {
        refuse("--guild differs from the configured GUILD_ID (or GUILD_ID is unset)");
    }

    let db = open_db(&args, true).await;
    let outcome = async {
        let Some(member) = member.flatten() else {
            let confirm = args.has("confirm-coverage");
            if apply && !set_support_coverage(db.pool(), guild, confirm).await? {
                refuse(
                    "this database belongs to another guild, or a guild purge deleted this guild's hides here",
                );
            }
            let (recorded, confirmed) = support_coverage(db.pool(), guild).await?;
            println!("{}", headline(apply));
            println!("  support hides on record: {recorded}");
            println!(
                "  coverage: {}",
                if confirmed {
                    "confirmed"
                } else {
                    "not confirmed, so both services withhold their boards"
                }
            );
            if confirm {
                println!("{COVERAGE_WARNING}");
            }
            return Ok(());
        };
        if apply {
            set_leaderboard_opt_out(
                db.pool(),
                guild,
                member,
                HideSource::Support,
                args.has("hide"),
            )
            .await?;
        }
        println!("{}", headline(apply));
        for (label, source) in [
            ("support", HideSource::Support),
            ("discord", HideSource::Discord),
            ("website", HideSource::Web),
        ] {
            let hidden = leaderboard_opted_out(db.pool(), guild, member, source).await?;
            println!("  {label} hide: {}", if hidden { "on" } else { "off" });
        }
        let analytics = is_opted_out(&db, &guild.to_string(), &member.to_string()).await?;
        println!(
            "  analytics opt-out: {}",
            if analytics { "on" } else { "off" }
        );
        Ok::<(), sqlx::Error>(())
    }
    .await;
    db.close().await;
    match outcome {
        Ok(()) => 0,
        Err(error) => {
            let code = error.as_database_error().and_then(|error| error.code());
            eprintln!(
                "leaderboard hide failed (is migration 0511 applied?): SQLSTATE {}",
                code.as_deref().unwrap_or("none")
            );
            1
        }
    }
}

#[tokio::main]
async fn main() {
    std::process::exit(run().await);
}
