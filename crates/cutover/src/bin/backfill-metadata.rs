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

/// The only origin a capture check may trust, as in
/// `scripts/ci/production_statbot_backfill.py`.
const PRODUCTION_ORIGIN: &str = "https://two-bot-next-production.5150.workers.dev";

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
        let origin = std::env::var("PRODUCTION_WORKER_URL").ok();
        return require_capture(origin.as_deref(), fetch_readiness).map_err(|e| e.to_string());
    }
    if let Some(mode) = args.get("protected-history") {
        return protected_history(&args, mode).await;
    }
    if args.has("help") {
        eprintln!("Usage: backfill-metadata --apply --guild ID --channel ID [--max-pages=N] [--allow-live-guild]\n\
                   Requires TWO_ANALYTICS_BACKFILL_ENABLED=1. Maximum {MAX_PAGES_PER_RUN} history pages per invocation.\n\
                   --check-statbot-capture only reads production readiness and requires PRODUCTION_WORKER_URL.\n\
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
    if matches!(mode, "restore" | "recovery-preflight") {
        let live = open_db(args, true).await;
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
    let bounds = history_bounds(args, mode, OffsetDateTime::now_utc())?;
    let live = open_db(args, true).await;
    let (cursor, before) = bounds.page_before(live.pool(), scope).await?;
    let token = std::env::var("DISCORD_TOKEN").map_err(|_| "Discord token required.")?;
    let rest = RestClient::from_env(token, None)
        .await
        .map_err(|_| "Discord admission unavailable.")?;
    let page = backfill_history::read_bounded_page(live.pool(), &rest, scope, Some(before), rows)
        .await
        .map_err(|e| e.to_string())?;
    if mode == "dry-run" || page.is_empty() {
        let exhausted = page.is_empty() && cursor == Some(before);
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

/// The checkpoint the operator pinned for this page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Checkpoint {
    /// Dry-run discovery only: accept whatever cursor is stored.
    Resume,
    /// No stored cursor may exist.
    Start,
    /// The stored cursor must equal this snowflake.
    Stored(Id<MessageMarker>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HistoryBounds {
    cutoff: Id<MessageMarker>,
    checkpoint: Checkpoint,
}

/// Validate the cutoff and checkpoint inputs before opening Postgres or
/// contacting Discord. Apply must pin `start` or the stored snowflake.
fn history_bounds(args: &Args, mode: &str, now: OffsetDateTime) -> Result<HistoryBounds, String> {
    let cutoff: Id<MessageMarker> = args
        .get("before")
        .and_then(|id| id.parse().ok())
        .ok_or("Invalid history ceiling.")?;
    let created = two_bot_cutover::snowflake_to_date_ms(&cutoff.to_string()).map(i128::from);
    if created.is_none_or(|ms| ms > now.unix_timestamp_nanos() / 1_000_000) {
        return Err("History ceiling is in the future.".into());
    }
    let checkpoint = match (mode, args.get("expected-cursor")) {
        ("dry-run", None | Some("resume")) => Checkpoint::Resume,
        (_, Some("start")) => Checkpoint::Start,
        (_, Some(id)) if id != "resume" => id
            .parse()
            .map(Checkpoint::Stored)
            .map_err(|_| "Invalid history checkpoint.")?,
        _ => return Err("Apply requires --expected-cursor=start or the stored checkpoint.".into()),
    };
    if matches!(checkpoint, Checkpoint::Stored(id) if id >= cutoff) {
        return Err("History checkpoint must be below the ceiling.".into());
    }
    Ok(HistoryBounds { cutoff, checkpoint })
}

impl HistoryBounds {
    /// Refuse a stored cursor that differs from the pinned checkpoint, then
    /// return it with the exclusive ceiling for the bounded read.
    async fn page_before(
        self,
        pool: &sqlx::PgPool,
        scope: HistoryChannel,
    ) -> Result<(Option<Id<MessageMarker>>, Id<MessageMarker>), String> {
        let cursor = scope.cursor(pool).await.map_err(|e| e.to_string())?;
        let pinned = match self.checkpoint {
            Checkpoint::Resume => true,
            Checkpoint::Start => cursor.is_none(),
            Checkpoint::Stored(id) => cursor == Some(id),
        };
        if !pinned {
            return Err("Stored cursor differs from the requested checkpoint.".into());
        }
        Ok((
            cursor,
            cursor.map_or(self.cutoff, |stored| stored.min(self.cutoff)),
        ))
    }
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

fn require_capture(
    origin: Option<&str>,
    fetch: impl FnOnce(&str) -> Option<Vec<u8>>,
) -> Result<(), HistoryError> {
    let origin = origin
        .filter(|origin| *origin == PRODUCTION_ORIGIN)
        .ok_or(HistoryError::CaptureOrigin)?;
    fetch(&format!("{origin}/readyz"))
        .filter(|reply| capture_ready(reply))
        .map(drop)
        .ok_or(HistoryError::CaptureUnavailable)
}

/// The reply body, then a newline and the HTTP status code.
fn fetch_readiness(url: &str) -> Option<Vec<u8>> {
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
            url,
        ])
        .output()
        .ok()?;
    response.status.success().then_some(response.stdout)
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

    fn snowflake_at(at: OffsetDateTime) -> Id<MessageMarker> {
        let millis = (at.unix_timestamp_nanos() / 1_000_000).try_into().unwrap();
        two_bot_cutover::date_to_snowflake(millis).parse().unwrap()
    }

    fn argv(mode: &str, before: Id<MessageMarker>, cursor: Option<&str>) -> Args {
        let mut argv = vec![
            format!("--protected-history={mode}"),
            "--guild=100000000000000001".into(),
            "--channel=20".into(),
            "--max-rows=1".into(),
            format!("--before={before}"),
        ];
        argv.extend(cursor.map(|c| format!("--expected-cursor={c}")));
        Args::parse(&argv)
    }

    #[tokio::test]
    async fn history_inputs_refuse_a_future_cutoff_and_an_unpinned_apply() {
        assert!(
            std::env::var_os("TWO_DATABASE_URL").is_none(),
            "the ordering proof needs open_db to exit when reached"
        );
        let now = OffsetDateTime::now_utc();
        let past = snowflake_at(now - time::Duration::days(1));
        let future = snowflake_at(now + time::Duration::minutes(5));
        for mode in ["dry-run", "apply"] {
            assert_eq!(
                history_bounds(&argv(mode, future, Some("start")), mode, now),
                Err("History ceiling is in the future.".into())
            );
        }
        assert_eq!(
            protected_history(&argv("dry-run", future, None), "dry-run").await,
            Err("History ceiling is in the future.".into())
        );
        let unpinned =
            Err("Apply requires --expected-cursor=start or the stored checkpoint.".into());
        for cursor in [None, Some("resume")] {
            assert_eq!(
                history_bounds(&argv("apply", past, cursor), "apply", now),
                unpinned
            );
        }
        assert_eq!(
            history_bounds(&argv("apply", past, Some(&past.to_string())), "apply", now),
            Err("History checkpoint must be below the ceiling.".into())
        );
        for cursor in ["", "0", "abc"] {
            assert!(history_bounds(&argv("apply", past, Some(cursor)), "apply", now).is_err());
        }
        let bounds = |mode, cursor| history_bounds(&argv(mode, past, cursor), mode, now);
        let checkpoint = |mode, cursor| bounds(mode, cursor).map(|b| b.checkpoint);
        assert_eq!(checkpoint("dry-run", None), Ok(Checkpoint::Resume));
        assert_eq!(
            checkpoint("dry-run", Some("resume")),
            Ok(Checkpoint::Resume)
        );
        assert_eq!(checkpoint("apply", Some("start")), Ok(Checkpoint::Start));
        assert_eq!(
            bounds("apply", Some("15")),
            Ok(HistoryBounds {
                cutoff: past,
                checkpoint: Checkpoint::Stored(Id::new(15))
            })
        );
    }

    #[tokio::test]
    async fn a_mismatched_checkpoint_refuses_before_the_bounded_read() {
        let url = std::env::var("TWO_TEST_DATABASE_URL").expect("test database bootstrap required");
        let live = TestDatabase::create(&url, &MIGRATOR).await.unwrap();
        let scope = HistoryChannel {
            guild: Id::new(10),
            channel: Id::new(20),
        };
        let cutoff = snowflake_at(OffsetDateTime::now_utc() - time::Duration::days(1));
        let stored = snowflake_at(OffsetDateTime::now_utc() - time::Duration::days(2));
        let gate =
            |checkpoint| HistoryBounds { cutoff, checkpoint }.page_before(live.pool(), scope);
        let refused = Err("Stored cursor differs from the requested checkpoint.".into());

        assert_eq!(gate(Checkpoint::Stored(stored)).await, refused);
        assert_eq!(gate(Checkpoint::Start).await, Ok((None, cutoff)));
        assert_eq!(gate(Checkpoint::Resume).await, Ok((None, cutoff)));
        sqlx::query("INSERT INTO public.backfill_cursors (family, cursor) VALUES ($1, $2)")
            .bind("history-metadata:10:20")
            .bind(stored.to_string())
            .execute(live.pool())
            .await
            .unwrap();
        assert_eq!(gate(Checkpoint::Start).await, refused);
        assert_eq!(gate(Checkpoint::Stored(cutoff)).await, refused);
        assert_eq!(
            gate(Checkpoint::Stored(stored)).await,
            Ok((Some(stored), stored))
        );
        assert_eq!(scope.cursor(live.pool()).await.unwrap(), Some(stored));
        live.close().await.unwrap();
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
    fn capture_check_refuses_a_missing_or_foreign_origin_without_a_request() {
        for origin in [
            None,
            Some(""),
            Some("https://two-bot-next-production.example.workers.dev"),
            Some("http://two-bot-next-production.5150.workers.dev"),
            Some("https://two-bot-next-production.5150.workers.dev/"),
        ] {
            let mut requests = 0;
            let result = require_capture(origin, |_| {
                requests += 1;
                Some(b"{\"statbot_capture_active\":true}\n200".to_vec())
            });
            assert!(result.is_err(), "{origin:?} passed");
            assert_eq!(requests, 0, "{origin:?} sent a request");
        }
    }

    #[test]
    fn capture_check_reads_readiness_from_the_configured_production_origin() {
        let check = |reply: Option<&[u8]>| {
            let origin = "https://two-bot-next-production.5150.workers.dev";
            require_capture(Some(origin), |url| {
                assert_eq!(url, format!("{origin}/readyz"));
                reply.map(<[u8]>::to_vec)
            })
        };
        assert!(check(Some(b"{\"statbot_capture_active\":true}\n200")).is_ok());
        assert!(check(Some(b"{\"statbot_capture_active\":false}\n200")).is_err());
        assert!(check(None).is_err());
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
