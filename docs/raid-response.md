# Raid response: operator evidence and removal

Port of the legacy [RAID-RESPONSE.md](https://github.com/TogetherWeOwn/two-bot/blob/main/docs/RAID-RESPONSE.md), [raid-list.ts](https://github.com/TogetherWeOwn/two-bot/blob/main/scripts/raid-list.ts), [raidRemoval.ts](https://github.com/TogetherWeOwn/two-bot/blob/main/src/moderation/raidRemoval.ts) and [decision tests](https://github.com/TogetherWeOwn/two-bot/blob/main/test/unit.raidremoval.test.ts). Historical raid counts are not current authorization and are not embedded in these tools.

## Look before acting

Discord verification and membership screening govern participation, not membership. An old farm account can join and never accept the rules. AutoMod's content rules do not prevent a join raid. Conversely, a genuine invite surge can resemble a raid: a risk flag is evidence to review, not proof that someone should be removed.

The core raid-watch and join-risk contracts (`crates/core/src/raid.rs`, `crates/bot/src/join_risk_runtime.rs`) remain alert/flag-only. This tool is separate, manually invoked, and does not enable containment runtime or scheduled removal. Review attribution and activity, authorize a specific cohort, and use Discord's reversible invite pause if necessary. Server safety-setting changes are a separate operator decision.

## Two tools, two decisions

`raid-list` exports flagged join evidence for an explicit guild and half-open UTC window `[--from, --to)`. JSON and CSV carry string snowflakes and provenance; no usernames or message contents are fetched. Protect these files as member metadata, do not commit them, and prune them under your operational retention policy. Exporting a list never kicks, bans or messages anyone.

`raid-remove` reads a reviewed file; it never discovers additional targets. The default is a **network-free dry run**: no Discord client, token or membership request is constructed. A dry run reports intent, not a verified promise that every target is removable. Execution re-reads membership and protection immediately before each kick, and may keep members that changed roles after the report.

Execution requires `--execute --expect N`, where N is the exact unique input count, and a moderation `--reason`. Neither an environment variable nor a risk score can arm removal. The live-guild fence must also be deliberately opened with `--allow-live-guild`; that flag is a technical guard, not moderation authorization or cutover approval.

Example (supply the approved guild/window/count, never copy a historical count):

```sh
umask 077
mkdir -p data
cargo run -p two-bot-cutover --bin raid-list -- --guild "$GUILD" \
  --from "$FROM" --to "$TO" --format json > data/raid-cohort.json
cargo run -p two-bot-cutover --bin raid-remove -- --guild "$GUILD" \
  --ids-from data/raid-cohort.json --audit data/raid-cohort-audit.jsonl
# Only after reviewing the file and authorizing the unique count:
cargo run -p two-bot-cutover --bin raid-remove -- --guild "$GUILD" \
  --ids-from data/raid-cohort.json --audit data/raid-cohort-audit.jsonl \
  --execute --expect "$APPROVED_COUNT" --reason "$APPROVED_REASON" \
  --protected-roles "$PROTECTED_ROLE_IDS"
```

`--protected-roles` is optional but should include community-specific protected roles. Guild owner, the executing bot, all bots, staff roles with dangerous moderation/management permissions, and targets at or above the bot's highest role are always protected. Unknown roles, missing bot permissions or unreadable safety responses stop the run. CSV is `guild_id,member_id,joined_at,score`; JSON also includes source/reason evidence. A plain string-ID array or one-ID-per-line file (comments allowed) is accepted for hand-reviewed cohorts. Bad entries and cross-guild JSON/CSV refuse the whole file. An empty report is valid evidence of no cohort, but removal refuses an empty list.

The list query suppresses bots, members already left, and accounts with recorded message/voice participation in the projection or funnel. Any surviving first/second/third-message or voice start/end event protects, including a standalone voice end whose start was not observed. Non-null activity timestamps also protect when first milestones are missing. This is intentionally stricter than blindly removing every risk flag. The list uses the existing schema read-only (no automatic migrations); migration `0360_join_risk_flags.sql` provides the legacy evidence shape for cutover. It does not create flags or activate the containment runtime. An absent schema fails loudly rather than emitting an empty cohort.

Exit codes: `0` clean; `1` reached-account failures/abort; `2` refusal or audit failure. Dry-run summary includes reached/skipped/failure counts; per-account intent is in the private JSONL audit. Execution requires only `DISCORD_TOKEN`, never a fallback credential. Neither the CLI nor its environment can redirect that token to an arbitrary API host; loopback mock injection is a library-test seam only.

It **kicks, never bans**. A kicked account can rejoin through the rules gate. There is no automatic escalation from kick to ban.

## Audit and resume

Keep one audit file per approved cohort. The audit file is capped at 8 MiB (one record per reached target per pass, dry runs included). The preflight budgets 320 bytes per pending record, so on an empty audit it refuses a run of more than about 26,200 pending targets even though actual records are smaller. The tool refuses before any removal when the pending records cannot fit, and it never writes past the cap. Split a larger cohort into separately approved cohorts, each with its own audit file; this refusal does not mean the evidence is damaged. Audit preflight requires a regular file verified on its opened descriptor; devices and FIFOs are refused before history reads or Discord client/token access. On supported Unix filesystems, initialization syncs both the file and its resolved parent directory before execution, including relative audit paths. Initialization or directory-sync errors fail closed; platforms without supported directory durability refuse the audit. Every reached target has an outcome, including dry-run intent, protection refusals, missing members and transport failures. The file is appended and fsynced before the next target is considered. A write failure ends the run; it must never silently proceed without an audit. A malformed or unterminated prior record refuses resume until the evidence is inspected and repaired; the tool never truncates or silently repairs it.

Execute outcomes `kicked` and `already_gone` are terminal for that guild/member in that audit file. A later dry-run line cannot re-arm an earlier kick. Resume with the same input and audit file: settled targets are skipped without Discord requests; failures remain retryable. If an approved target genuinely rejoins, review it as a new cohort with a new audit file. A crash between kick and audit converges through a fresh membership 404 on resume.

The shared executor preserves legacy kick pacing (350 ms), rate-limit handling, and four retries. Every actual DELETE attempt, including retries, requires a fresh protection snapshot after pacing/backoff; guild/bot/catalog reads come first and target membership is the final network read before the kick. The shared kick lane remains reserved across authorization and the bounded DELETE exchange, including concurrent callers; its timestamp is set at actual send start, with no extra pacing wait after the final target read. A newly protected target receives no further DELETE. If a preceding DELETE timed out or lost its transport outcome, however, protection cannot undo that in-flight request: audit `failed` and abort with a nonzero result, not a clean `protected` outcome. A definitive 429 refusal alone does not create mutation uncertainty. Each strict safety-read exchange (headers and body) has a five-second deadline; a safety-read timeout is audited as failure and aborts the run. DELETE exchanges have the same full-exchange deadline and use the bounded retry budget with fresh authorization. A timed-out mutation may already have applied: a timeout is not proof that the target stayed in the guild, and the retry must resolve fresh membership/protection. Exhausted deadlines are audited as failure before considering another target. Three consecutive member failures abort the cohort rather than repeating a systemic error down the whole list. Authentication/permission refusal stops immediately: do not try a different token or hunt for a credential. Fix access through its authorized provisioner before resuming.

Do not run simultaneous removals using the same audit file, including symlink or hard-link aliases. The tool holds a nonblocking exclusive OS lock on the opened file for the audit lifetime. The lock releases when the file closes, including on process exit; no pathname sidecar lock needs clearing. Unknown outcome names or unsupported mode/outcome combinations refuse resume rather than re-arming a target.

## Verification boundary

Tests use pure fixtures, loopback mock REST, and disposable agent-testdb/CI service containers behind the existing test-database guard. No test, probe or verification belongs against staging or production databases or guilds. Shipping the binaries is not evidence of a live removal, deployment, or containment activation.

SQL parameters are bound rather than interpolated, following the [SQLx 0.9 prepared-query contract](https://docs.rs/sqlx/0.9.0/sqlx/fn.query.html#dynamic-input-parameter-binding-with-querybind).
