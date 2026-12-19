//! Operator handle for a leaderboard hide a member asked server staff for
//! (`docs/runbook.md`, "Hide a member from leaderboards"). Dry run by default:
//! it prints which hides apply and writes nothing.
//!
//! It only ever writes the support hide. A member's Discord, website and
//! analytics choices are theirs to clear.
//!
//! Exit codes: 0 ok (no change counts as ok), 1 database failure,
//! 2 usage or refused target.

#![allow(clippy::print_stdout)]

use two_bot_core::voice_seeding_store::{
    leaderboard_opted_out, set_leaderboard_opt_out, HideSource,
};
use two_bot_cutover::{
    cli::{open_db, require_guild, require_guild_read, Args},
    privacy::is_opted_out,
};

const USAGE: &str = "Usage: leaderboard-support-hide --guild <ID> --member <ID> (--hide | --clear) [--apply] [--allow-live-guild]\n\
    Dry run by default: prints which hides apply; writes nothing.\n\
    Env: GUILD_ID (configured guild; --guild must match), TWO_DATABASE_URL.\n\
    Exit codes: 0 ok, 1 database failure, 2 usage or refused target.";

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
                "hide" | "clear" | "apply" | "allow-live-guild"
            )
        })
        || args
            .values
            .keys()
            .any(|key| !matches!(key.as_str(), "guild" | "member"))
        || args.has("hide") == args.has("clear")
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
    let (Ok(guild), Some(member)) = (
        guild.parse::<u64>(),
        args.get("member")
            .and_then(two_bot_core::internal_actions::canonical_snowflake_id),
    ) else {
        refuse("--guild and --member must be Discord IDs");
    };
    if configured.trim().parse::<u64>().ok() != Some(guild) {
        refuse("--guild differs from the configured GUILD_ID (or GUILD_ID is unset)");
    }

    let db = open_db(&args, true).await;
    let outcome = async {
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
        println!(
            "{}",
            if apply {
                "APPLIED"
            } else {
                "DRY RUN (no writes)"
            }
        );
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
