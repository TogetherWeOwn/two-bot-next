use two_bot_cutover::{
    backfill_history::{self, MAX_PAGES_PER_RUN},
    backfill_metadata::HistoryChannel,
    cli::{open_db, require_guild, Args},
    RestClient,
};

#[tokio::main]
async fn main() -> std::process::ExitCode {
    if let Err(message) = run().await {
        eprintln!("{message}");
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}

async fn run() -> Result<(), String> {
    let args = Args::parse(&std::env::args().skip(1).collect::<Vec<_>>());
    if args.has("help") {
        eprintln!("Usage: backfill-metadata --apply --guild ID --channel ID [--max-pages=N] [--allow-live-guild]\n\
                   Requires TWO_ANALYTICS_BACKFILL_ENABLED=1. Maximum {MAX_PAGES_PER_RUN} pages per invocation.");
        return Ok(());
    }
    if std::env::var("TWO_ANALYTICS_BACKFILL_ENABLED").as_deref() != Ok("1") || !args.has("apply") {
        return Err(
            "Historical metadata backfill is disabled. Activation and --apply are required.".into(),
        );
    }
    let guild = require_guild(&args, "guild")
        .parse()
        .map_err(|_| "Invalid guild ID.")?;
    let channel = args
        .get("channel")
        .and_then(|id| id.parse().ok())
        .ok_or("Invalid channel ID.")?;
    let max_pages = args.max_pages(5)?;
    if max_pages > MAX_PAGES_PER_RUN {
        return Err("Page budget exceeds the maximum for this command.".into());
    }
    let token = std::env::var("DISCORD_TOKEN")
        .or_else(|_| std::env::var("DISCORD_BOT_TOKEN"))
        .map_err(|_| "Discord token required.")?;
    let rest = RestClient::from_env(token, None)
        .await
        .map_err(|_| "Discord admission unavailable.")?;
    let db = open_db(&args, true).await;
    let complete = backfill_history::run(
        db.pool(),
        &rest,
        HistoryChannel { guild, channel },
        max_pages,
    )
    .await
    .map_err(|error| error.to_string())?;
    let status = if complete {
        "History window complete."
    } else {
        "Page cap reached. Re-run to resume."
    };
    eprintln!("{} Discord requests. {status}", rest.requests());
    Ok(())
}
