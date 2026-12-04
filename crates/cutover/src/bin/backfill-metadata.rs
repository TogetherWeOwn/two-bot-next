use std::{fs::OpenOptions, io::Write};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};
use two_bot_cutover::{
    backfill_history::{self, MAX_PAGES_PER_RUN},
    backfill_metadata::{HistoryChannel, HistoryError, PAGE_SIZE},
    backfill_metadata_restore::{self, PageChange, PageReceipt},
    backfill_snapshot::Snapshot,
    cli::{open_db, require_guild, Args},
    RestClient,
};

enum Scope {
    History(HistoryChannel),
    Snapshot(Snapshot),
}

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
    if let Some(mode) = args.get("protected-history") {
        return protected_history(&args, mode).await;
    }
    if args.has("help") {
        eprintln!("Usage: backfill-metadata --apply --guild ID --channel ID [--max-pages=N] [--allow-live-guild]\n\
                   Requires TWO_ANALYTICS_BACKFILL_ENABLED=1. Maximum {MAX_PAGES_PER_RUN} history pages per invocation.\n\
                   For a snapshot, use --snapshot RESOURCE [--cursor VALUE]. See the backfill runbook.");
        return Ok(());
    }
    let snapshot = args.has("snapshot");
    if !args.has("apply")
        || (!snapshot && std::env::var("TWO_ANALYTICS_BACKFILL_ENABLED").as_deref() != Ok("1"))
    {
        return Err(
            "Historical metadata backfill is disabled. Activation and --apply are required.".into(),
        );
    }
    let guild = require_guild(&args, "guild")
        .parse()
        .map_err(|_| "Invalid guild ID.")?;
    let scope = if snapshot {
        let snapshot = Snapshot::parse(guild, &args)?;
        snapshot.require_activation()?;
        Scope::Snapshot(snapshot)
    } else {
        let channel = args
            .get("channel")
            .and_then(|id| id.parse().ok())
            .ok_or("Invalid channel ID.")?;
        Scope::History(HistoryChannel { guild, channel })
    };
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
    let scope = match scope {
        Scope::History(scope) => scope,
        Scope::Snapshot(snapshot) => {
            if let Some(cursor) = snapshot.run(db.pool(), &rest).await? {
                eprintln!("Continue with --cursor={cursor}");
            }
            return Ok(());
        }
    };
    let complete = backfill_history::run(db.pool(), &rest, scope, max_pages)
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

async fn protected_history(args: &Args, mode: &str) -> Result<(), String> {
    if !matches!(mode, "dry-run" | "apply" | "restore")
        || args.has("snapshot")
        || (mode != "dry-run"
            && std::env::var("TWO_ANALYTICS_BACKFILL_ENABLED").as_deref() != Ok("1"))
    {
        return Err("Invalid or inactive protected history mode.".into());
    }
    let rows = args
        .get("max-rows")
        .and_then(|n| n.parse::<u16>().ok())
        .filter(|n| (1..=PAGE_SIZE).contains(n))
        .ok_or("Invalid row cap.")?;
    let guild = require_guild(args, "guild")
        .parse()
        .map_err(|_| "Invalid guild ID.")?;
    let channel = args
        .get("channel")
        .and_then(|id| id.parse().ok())
        .ok_or("Invalid channel ID.")?;
    let scope = HistoryChannel { guild, channel };
    let live = open_db(args, true).await;
    if mode == "restore" {
        let receipt = parse_receipt(args.get("restore-receipt").unwrap_or_default())?;
        let copy = isolated_copy().await?;
        backfill_metadata_restore::restore(live.pool(), copy.pool(), scope, &receipt)
            .await
            .map_err(|e| e.to_string())?;
        return write_history_summary(format_args!("Scoped backfill restore verified."));
    }
    let cursor = scope.cursor(live.pool()).await.map_err(|e| e.to_string())?;
    let expected = args.get("expected-cursor").unwrap_or("resume");
    if expected != "resume"
        && cursor.map_or_else(|| "start".into(), |id| id.to_string()) != expected
    {
        return Err("Stored cursor differs from the requested checkpoint.".into());
    }
    let token = std::env::var("DISCORD_TOKEN").map_err(|_| "Discord token required.")?;
    let rest = RestClient::from_env(token, None)
        .await
        .map_err(|_| "Discord admission unavailable.")?;
    let cutoff = args
        .get("before")
        .and_then(|id| id.parse().ok())
        .ok_or("Invalid history ceiling.")?;
    let before = Some(cursor.map_or(cutoff, |stored| stored.min(cutoff)));
    let page = backfill_history::read_bounded_page(live.pool(), &rest, scope, before, rows)
        .await
        .map_err(|e| e.to_string())?;
    if mode == "dry-run" || page.is_empty() {
        return write_history_summary(format_args!(
            "{mode}: {} source rows, no history writes.",
            page.len()
        ));
    }
    let copy = isolated_copy().await?;
    let receipt = backfill_metadata_restore::rehearse_and_apply(
        live.pool(),
        copy.pool(),
        scope,
        cursor,
        &page,
        record_pending_receipt,
    )
    .await
    .map_err(|e| e.to_string())?;
    let instant = receipt
        .at
        .format(&Rfc3339)
        .map_err(|_| "Cannot format receipt.")?;
    write_history_summary(format_args!(
        "Scoped restore rehearsed. Committed {} source rows. Restore receipt: {} {} {} {}",
        page.len(),
        instant,
        receipt.baseline,
        receipt.change.raw,
        receipt.change.days
    ))
}

fn write_history_summary(summary: std::fmt::Arguments<'_>) -> Result<(), String> {
    use std::io::Write;
    writeln!(std::io::stdout().lock(), "{summary}")
        .map_err(|_| "Cannot write history summary.".into())
}

fn record_pending_receipt(receipt: &PageReceipt) -> Result<(), HistoryError> {
    let path = std::env::var_os("GITHUB_STEP_SUMMARY").ok_or(HistoryError::Invalid)?;
    let mut file = OpenOptions::new()
        .append(true)
        .open(path)
        .map_err(|_| HistoryError::Invalid)?;
    let instant = receipt
        .at
        .format(&Rfc3339)
        .map_err(|_| HistoryError::Invalid)?;
    writeln!(
        file,
        "Pending restore receipt. Verify the cursor timestamp before restoring.\n\n`{} {} {} {}`",
        instant, receipt.baseline, receipt.change.raw, receipt.change.days
    )
    .and_then(|()| file.sync_data())
    .map_err(|_| HistoryError::Invalid)
}

async fn isolated_copy() -> Result<two_bot_cutover::CutoverDb, String> {
    let url =
        std::env::var("STATBOT_COPY_DATABASE_URL").map_err(|_| "Restore copy is required.")?;
    if std::env::var("TWO_DATABASE_URL").as_deref() == Ok(url.as_str()) {
        return Err("Restore copy must be isolated.".into());
    }
    two_bot_cutover::connect(&url, 1, true)
        .await
        .map_err(|_| "Restore copy is unavailable.".into())
}

fn parse_receipt(input: &str) -> Result<PageReceipt, &'static str> {
    let mut fields = input.split_ascii_whitespace();
    let at = fields
        .next()
        .and_then(|s| OffsetDateTime::parse(s, &Rfc3339).ok());
    let hash = fields
        .next()
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()));
    let bounded = |s: &str| {
        s.parse::<i64>()
            .ok()
            .filter(|n| (0..=i64::from(PAGE_SIZE)).contains(n))
    };
    match (
        at,
        hash,
        fields.next().and_then(bounded),
        fields.next().and_then(bounded),
        fields.next(),
    ) {
        (Some(at), Some(baseline), Some(raw), Some(days), None) => Ok(PageReceipt {
            at,
            baseline: baseline.into(),
            change: PageChange { raw, days },
        }),
        _ => Err("Invalid scoped restore receipt."),
    }
}
