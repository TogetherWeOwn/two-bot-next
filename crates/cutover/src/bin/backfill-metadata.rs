use std::{fs::OpenOptions, io::Write, path::Path, process::Command};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};
use twilight_model::id::{marker::MessageMarker, Id};
use two_bot_cutover::{
    backfill_history::{self, MAX_PAGES_PER_RUN},
    backfill_metadata::{HistoricalMessage, HistoryChannel, HistoryError, PAGE_SIZE},
    backfill_metadata_restore::{self, PageChange, PageReceipt, RecoveryOutcome},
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
    if args.has("check-statbot-capture") {
        return require_capture().map_err(|e| e.to_string());
    }
    if let Some(mode) = args.get("protected-history") {
        return protected_history(&args, mode).await;
    }
    if args.has("help") {
        eprintln!("Usage: backfill-metadata --apply --guild ID --channel ID [--max-pages=N] [--allow-live-guild]\n\
                   Requires TWO_ANALYTICS_BACKFILL_ENABLED=1. Maximum {MAX_PAGES_PER_RUN} history pages per invocation.\n\
                   For a pending protected history receipt, see recovery-preflight in the backfill runbook.\n\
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
    if !matches!(mode, "dry-run" | "apply" | "restore" | "recovery-preflight")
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
    if matches!(mode, "restore" | "recovery-preflight") {
        let receipt = parse_receipt(args.get("restore-receipt").unwrap_or_default())?;
        let copy = isolated_copy().await?;
        if mode == "recovery-preflight" {
            let outcome = backfill_metadata_restore::recovery_preflight(
                live.pool(),
                copy.pool(),
                scope,
                &receipt,
            )
            .await
            .map_err(|e| e.to_string())?;
            let verdict = match outcome {
                RecoveryOutcome::ExactMatch => "exact-match",
                RecoveryOutcome::UnchangedBaseline => "unchanged-baseline",
                RecoveryOutcome::Investigate => return Err("investigate".into()),
            };
            return write_history_summary(format_args!("{verdict}"));
        }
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
        // An empty page under the stored cursor means the channel start was reached.
        let exhausted = page.is_empty() && cursor.is_some() && before == cursor;
        return write_history_summary(format_args!(
            "{mode}: {} source rows, no history writes. Stored cursor: {}.",
            page.len(),
            cursor_report(cursor, exhausted)
        ));
    }
    let copy = isolated_copy().await?;
    let summary =
        std::env::var_os("GITHUB_STEP_SUMMARY").ok_or_else(|| HistoryError::Invalid.to_string())?;
    let report = apply_history_page(
        live.pool(),
        copy.pool(),
        scope,
        cursor,
        &page,
        Path::new(&summary),
    )
    .await?;
    write_history_summary(format_args!("{report}"))
}

async fn apply_history_page(
    live: &sqlx::PgPool,
    copy: &sqlx::PgPool,
    scope: HistoryChannel,
    cursor: Option<Id<MessageMarker>>,
    page: &[HistoricalMessage],
    summary: &Path,
) -> Result<String, String> {
    let next = page.last().map(|row| row.id);
    let receipt =
        backfill_metadata_restore::rehearse_and_apply(live, copy, scope, cursor, page, |receipt| {
            record_pending_receipt(summary, receipt, next)
        })
        .await
        .map_err(|e| e.to_string())?;
    let instant = receipt
        .at
        .format(&Rfc3339)
        .map_err(|_| "Cannot format receipt.")?;
    Ok(format!(
        "Scoped restore rehearsed. Committed {} source rows. New cursor: {}. Restore receipt: {} {} {} {}",
        page.len(),
        cursor_report(next, false),
        instant,
        receipt.baseline,
        receipt.change.raw,
        receipt.change.days
    ))
}

fn require_capture() -> Result<(), HistoryError> {
    let response = Command::new("/usr/bin/curl")
        .env_clear()
        .args([
            "-q",
            "-fsS",
            "--proto",
            "=https",
            "--max-time",
            "5",
            "--max-filesize",
            "65536",
            "--write-out",
            "\n%{http_code}",
            "https://two-bot-next-production.5150.workers.dev/readyz",
        ])
        .output()
        .map_err(|_| HistoryError::CaptureUnavailable)?;
    if response.status.success() && capture_ready(&response.stdout) {
        Ok(())
    } else {
        Err(HistoryError::CaptureUnavailable)
    }
}

fn capture_ready(output: &[u8]) -> bool {
    #[derive(serde::Deserialize)]
    struct Readiness {
        statbot_capture_active: bool,
    }
    output
        .split_last_chunk::<4>()
        .is_some_and(|(body, status)| {
            status == b"\n200"
                && body.len() <= 65_536
                && serde_json::from_slice::<Readiness>(body)
                    .is_ok_and(|ready| ready.statbot_capture_active)
        })
}

/// The checkpoint an operator passes back as `--expected-cursor`: `start` before the
/// first page, else the stored message ID. A message ID carries no member data.
fn cursor_report(cursor: Option<Id<MessageMarker>>, exhausted: bool) -> String {
    match cursor {
        None => "start (unset)".into(),
        Some(id) if exhausted || backfill_history::past_window(id) => format!("{id} (done)"),
        Some(id) => format!("{id} (in progress)"),
    }
}

fn write_history_summary(summary: std::fmt::Arguments<'_>) -> Result<(), String> {
    writeln!(std::io::stdout().lock(), "{summary}")
        .map_err(|_| "Cannot write history summary.".into())
}

fn record_pending_receipt(
    path: &Path,
    receipt: &PageReceipt,
    cursor: Option<Id<MessageMarker>>,
) -> Result<(), HistoryError> {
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
        "Pending restore receipt. Verify the cursor timestamp before restoring.\n\nStored cursor after this page: {}.\n\n`{} {} {} {}`",
        cursor_report(cursor, false),
        instant,
        receipt.baseline,
        receipt.change.raw,
        receipt.change.days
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

#[cfg(test)]
mod tests {
    use super::*;
    use two_bot_cutover::staging_migrate::MIGRATOR;
    use two_bot_testsupport::TestDatabase;

    #[tokio::test]
    async fn apply_requires_a_durable_receipt_and_reports_the_committed_page() {
        let url = std::env::var("TWO_TEST_DATABASE_URL").expect("test database bootstrap required");
        let live = TestDatabase::create(&url, &MIGRATOR).await.unwrap();
        let copy = TestDatabase::create(&url, &MIGRATOR).await.unwrap();
        let scope = HistoryChannel {
            guild: Id::new(10),
            channel: Id::new(20),
        };
        let yesterday = OffsetDateTime::now_utc() - time::Duration::days(1);
        let millis = (yesterday.unix_timestamp_nanos() / 1_000_000)
            .try_into()
            .unwrap();
        let id = two_bot_cutover::date_to_snowflake(millis).parse().unwrap();
        let page = [HistoricalMessage {
            id,
            author: Some(Id::new(40)),
        }];
        let summary = std::env::temp_dir().join(format!(
            "{}-statbot-summary",
            live.pool().connect_options().get_database().unwrap()
        ));

        assert!(
            apply_history_page(live.pool(), copy.pool(), scope, None, &page, &summary)
                .await
                .is_err()
        );
        assert_eq!(scope.cursor(live.pool()).await.unwrap(), None);
        drop(std::fs::File::create_new(&summary).unwrap());
        let result =
            apply_history_page(live.pool(), copy.pool(), scope, None, &page, &summary).await;
        let pending = std::fs::read_to_string(&summary);
        std::fs::remove_file(&summary).unwrap();

        let report = result.unwrap();
        let (status, receipt) = report.split_once("Restore receipt: ").unwrap();
        assert_eq!(
            status,
            format!("Scoped restore rehearsed. Committed 1 source rows. New cursor: {id} (in progress). ")
        );
        let pending = pending.unwrap();
        assert!(pending.contains(&format!(
            "Stored cursor after this page: {id} (in progress)."
        )));
        assert!(pending.ends_with(&format!("`{receipt}`\n")));
        let receipt = parse_receipt(receipt).unwrap();
        assert_eq!((receipt.change.raw, receipt.change.days), (1, 0));
        assert_eq!(scope.cursor(live.pool()).await.unwrap(), Some(id));
        assert_eq!(scope.cursor(copy.pool()).await.unwrap(), None);
        live.close().await.unwrap();
        copy.close().await.unwrap();
    }

    #[test]
    fn cursor_report_names_unset_in_progress_and_done() {
        let day = |days: i64| {
            let at = OffsetDateTime::now_utc() - time::Duration::days(days);
            let millis = (at.unix_timestamp_nanos() / 1_000_000).try_into().unwrap();
            two_bot_cutover::date_to_snowflake(millis)
                .parse::<Id<MessageMarker>>()
                .unwrap()
        };
        let recent = day(1);
        let expired = day(i64::from(two_bot_cutover::backfill_metadata::MAX_AGE_DAYS) + 1);

        assert_eq!(cursor_report(None, false), "start (unset)");
        assert_eq!(
            cursor_report(Some(recent), false),
            format!("{recent} (in progress)")
        );
        assert_eq!(
            cursor_report(Some(recent), true),
            format!("{recent} (done)")
        );
        assert_eq!(
            cursor_report(Some(expired), false),
            format!("{expired} (done)")
        );
    }

    #[test]
    fn only_a_live_production_capture_readiness_reply_passes() {
        for reply in [
            b"{\"statbot_capture_active\":false}\n200".as_slice(),
            b"{\"statbot_capture_active\":true}\n302",
            b"{\"statbot_capture_active\":false,\"statbot_capture_active\":true}\n200",
        ] {
            assert!(!capture_ready(reply));
        }
        assert!(capture_ready(b"{\"statbot_capture_active\":true}\n200"));
    }

    #[test]
    fn scoped_restore_receipt_rejects_malformed_and_unbounded_fields() {
        let at = "2026-12-04T17:00:00Z";
        let hash = "a".repeat(64);
        for invalid in [
            format!("yesterday {hash} 1 0"),
            format!("{at} short 1 0"),
            format!("{at} {hash} -1 0"),
            format!("{at} {hash} 1 {}", PAGE_SIZE + 1),
            format!("{at} {hash} 1 0 extra"),
        ] {
            assert!(parse_receipt(&invalid).is_err());
        }
    }
}
