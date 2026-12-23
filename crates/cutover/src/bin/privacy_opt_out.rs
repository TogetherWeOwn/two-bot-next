//! Opt one member out after the server owner approved their request.
//! See "Opt-out requests" in `docs/runbook.md`.

#![allow(clippy::print_stdout)]

use two_bot_cutover::{
    cli::{open_db, require_guild, Args},
    privacy::{is_opted_out, opt_out_member},
};

const HELP: &str = "Usage:
  privacy-opt-out --guild <ID> --member <ID> [--allow-live-guild]
      Show whether the member is opted out. Changes nothing.
  privacy-opt-out --guild <ID> --member <ID> --actor <label> --execute [--allow-live-guild]
      Delete the member's stored analytics and stop new ones, as /privacy opt-out does.
TWO_DATABASE_URL required.";

#[tokio::main]
async fn main() {
    let args = Args::parse(&std::env::args().skip(1).collect::<Vec<_>>());
    if args.has("help") {
        println!("{HELP}");
        return;
    }
    let guild = require_guild(&args, "guild");
    if let Err(error) = run(&args, &guild).await {
        eprintln!("privacy-opt-out: {error}");
        std::process::exit(2);
    }
}

async fn run(args: &Args, guild: &str) -> Result<(), String> {
    if !args.positionals.is_empty()
        || args
            .values
            .keys()
            .any(|key| !["guild", "member", "actor"].contains(&key.as_str()))
        || args
            .flags
            .iter()
            .any(|flag| !["execute", "allow-live-guild"].contains(&flag.as_str()))
    {
        return Err("unknown or malformed argument".into());
    }
    let member = args
        .get("member")
        .filter(|id| (17..=20).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit()))
        .ok_or("--member <snowflake> is required")?;
    let failed = |_| "query failed; check the authorized database and its schema".to_owned();
    let actor = match (args.has("execute"), args.get("actor")) {
        (true, None) => return Err("--execute needs --actor".into()),
        (false, Some(_)) => return Err("--actor needs --execute".into()),
        (_, actor) => actor,
    };
    let db = open_db(args, true).await;
    if let Some(actor) = actor {
        opt_out_member(&db, guild, member, actor)
            .await
            .map_err(failed)?;
    }
    let opted_out = is_opted_out(&db, guild, member).await.map_err(failed)?;
    db.close().await;
    println!(
        "{}",
        if opted_out {
            "opted out"
        } else {
            "not opted out"
        }
    );
    Ok(())
}
