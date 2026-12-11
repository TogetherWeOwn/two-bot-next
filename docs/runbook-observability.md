# Observability and escape detection

This runbook describes the shipped Cloudflare monitoring path for two-bot-next.
It does not authorize production mutations. Production is read-only during
incident triage; use the separately gated production deployment/rollback flow
only after identifying the affected build and following its approval contract.
No Gatus or third-party monitor is used.

## Where signals live

- **Worker and Durable Object logs:** Cloudflare Workers Observability, with
  unsampled invocations and seven-day retention in both named environments.
  `npm --prefix wrangler run logs -- --env staging --format pretty` tails Worker
  and DO logs only; it is not a Rust container log command.
- **Worker and Durable Object traces:** Select the staging or production
  Worker in Workers Observability and open **Traces**. Staging records every
  invocation. Production records a 10% head sample of invocations; its logs
  stay unsampled.
  Wrangler removes query strings from stored logs and traces. Use the Ray ID
  to find a request from its report.
- **Container logs:** Workers Observability's `containers` dataset, or the
  Cloudflare dashboard's logs for the affected Container application. The
  read-only `scripts/container_stdout_read.py --service <application-id>` query
  reads the dataset without starting the Container. See
  [startup diagnostics](startup-diagnostics.md#reading-container-stdout).
- **Readiness:** `/health` indicates the HTTP process responds;
  `/readyz` reports process, gateway, database, token-invalid state and build
  identity. A 503 includes the bounded readiness breakdown. `gateway_failure`
  carries the fixed-vocabulary phase/class plus the failing step and the
  SQLSTATE code (`failed_step`/`error_code`), never an SQL error message.
- **Metrics and alerts:** the Container exposes `/metrics` internally. The DO
  scrapes it on keepalive ticks, evaluates the rules in
  [`wrangler/src/alert-rules.ts`](../wrangler/src/alert-rules.ts), persists
  alert transitions, and writes structured alert events to Worker logs. The
  optional Discord channel notification is sent when `OPS_ALERT_FORWARDING`
  is exactly `on` and a channel ID and bot token are configured. The outbound
  URL contains the channel ID. The bot token goes in the Authorization
  header, which Workers fetch spans omit.
- **Deploy identity:** `/readyz` reports the Container's `build_revision` and
  `build_id`; deploy workflows stamp these values and gate on the expected
  revision. The Worker version ID is distinct from the Git SHA. Production
  release tags are created by the successful promotion flow, not by hand.

## Production Worker inventory

| Worker | Wrangler configuration | Logs and traces | HTML |
| --- | --- | --- | --- |
| `two-bot-next-production` | [`wrangler.toml`](../wrangler/wrangler.toml) | Full invocation logs, 10% trace sampling, query redaction | `GET /ops/dashboard` serves the Web Analytics beacon when the production site tag is set and Global Privacy Control is off. Other routes return data, plain text, or redirects. |
| `two-music-production` | [`music.wrangler.toml`](../wrangler/music.wrangler.toml) | Full invocation logs, 10% trace sampling, query redaction. The committed pool is 0 and Workers.dev is off. | Its HTTP entrypoint serves Discord interaction JSON, the staging smoke route, and empty refusals. |
| `two-music-followups-production` | [`music-followups.wrangler.toml`](../wrangler/music-followups.wrangler.toml) | Telemetry disabled across the private service. | Service binding only. |

The inventory above is complete for this repository: the three Workers are the
only production Workers, and `wrangler/test/observability-config.test.ts` and
`scripts/test_immutable_bot_promotion.py` pin their telemetry, including the
rendered production deploy config. Follow-ups stays off by design, so it is the
one documented exception to Logs and Traces.

The private `DiscordFollowups` RPC entrypoint sends the webhook URL. Fetch spans
would capture its credential even with query redaction. On the public Music
Worker, find a card reply or initial Lyrics edit by `request_id`. Logs use
`music_followup_outcome` for success and `music_followup_failed` for failures.
The sampled trace has one `music_followup_outcome` span with the same
`request_id`, `delivery` and `outcome` as the log. Delivery is `card_reply` or
`lyrics_initial`. Outcomes are `success`, `discord_refusal` for an HTTP refusal
after retries, or `rpc_failure` for binding, transport or relay input failures.
[Cloudflare span attributes](https://developers.cloudflare.com/workers/observability/traces/spans-and-attributes/)

The protected workflow deploys the relay before the caller. If recovery crosses
this RPC change, use the protected Music drain before switching to the older
pair. Rolling back the relay alone while the new caller serves leaves the outcome
methods unavailable. See [TWO Music recovery](production-deploy.md).

HTTP responses from both Worker entrypoints carry `x-request-id`. The edge
forwards a valid inbound ID or uses `RAY0000000` followed by the uppercase
Ray ID, with a generated ID as the fallback. To query native invocation
logs, strip `RAY0000000` and lowercase the remainder. Sampled HTTP root spans
carry the full `request_id` attribute. Every small plain-text GET error from the bot Worker (404, 401, 429, 5xx)
shows `Ref:` with the response ID; `withRequestId` adds it, so signed POST
bodies, JSON and larger bodies stay unchanged. `container_probe_failed` logs the
same `request_id`. Unexpected HTTP exceptions and dashboard polls show `Ref:`
too, as do Music Lyrics; a card refusal shows plain text and logs `music_interaction_refused`, which carries a
bounded `reason` (`refused` or `rpc_failure`).
Redirect failure logs and `worker_request_failed` include the full ID and a
bounded error class. For Music refusals, search for the full ID in
`music_interaction_refused`. Shared Discord router refusals carry a `Ref:`
without incrementing the failed-command count.

After promotion, use Cloudflare's Worker script settings API to read
`observability` for each deployed bot script. Check the serving SHA and the
`x-request-id` header on `/readyz`, then check the beacon on `/ops/dashboard`
at the production origin.

For Music, use the [launch telemetry receipt](#music-launch-telemetry-receipt)
to record both serving versions, telemetry settings and the expired-card
reference in Logs and Traces.

On an isolated site with full sampling, sign card and Lyrics presses with a test
key and unique synthetic tokens. Verify one outcome after relay retries under
each request ID in Logs and Traces. Check both sinks for zero matches on the
synthetic token, webhook URL and message body, including outbound URL span
fields. Record the serving SHA, run, time window and counts.

## Music launch telemetry receipt

The receipt pairs the public Music Worker's Logs and Traces readback with the
private Discord follow-up relay's telemetry-off verification. Generate it
from the successful protected Music production deploy and keep it with the
launch evidence.

### Use the verified deploy output

Use the first attempt of the successful `deploy-music-production` workflow
dispatched from `main` with the `release` or `production` action. Take the full Music source
SHA from the dispatch input in the run title. Set `run_id` and `music_sha`
from that run. The capture command selects the successful `music production`
job from the run's first attempt.

The job's **Deploy** step emits `production Discord delivery serves <version>
tagged <sha> with telemetry disabled` after checking the relay's single
serving version and Cloudflare's settings. The **Verify the served version**
step emits `production serves <version> tagged <sha>` after checking the
public Worker's single serving version. The receipt requires both lines
with the same source SHA and distinct version IDs. The relay line records
the deploy verifier's affirmative telemetry-off readback at deploy time.
The job summary alone carries the source SHA and leaves out both version IDs.

### Capture the public settings

Run the following during the protected launch watch using existing read access.
Check in Cloudflare Deployments that both scripts still serve the job's version
IDs at 100% before and after the settings capture. Script-level settings can
change without a new Worker version. Record the UTC capture time with the
receipt. The settings file keeps Logs and invocation logs enabled at a sample
rate of 1, Traces enabled at 0.1, and query-string redaction enabled.

```bash
set -euo pipefail
job_id=$(gh run view "$run_id" -R TogetherWeOwn/two-bot-next --attempt 1 \
  --json workflowName,event,headBranch,conclusion,displayTitle,jobs |
  jq -er --arg sha "$music_sha" '
    select(.workflowName == "deploy-music-production" and .event == "workflow_dispatch"
      and .headBranch == "main" and .conclusion == "success"
      and (.displayTitle == "music release \($sha)" or .displayTitle == "music production \($sha)"))
    | [.jobs[] | select(.name == "music production" and .conclusion == "success")]
    | select(length == 1) | .[0].databaseId')

printf 'header = "Authorization: Bearer %s"\n' "$CLOUDFLARE_API_TOKEN" |
  curl --config - --fail --silent --show-error --max-time 30 \
    "https://api.cloudflare.com/client/v4/accounts/${CLOUDFLARE_ACCOUNT_ID}/workers/scripts/two-music-production/script-settings" |
  jq -e 'select(.success == true and (.errors == null or .errors == []))
    | .result.observability
    | {enabled, redact_query_string, head_sampling_rate,
       logs: (.logs | {enabled, invocation_logs, head_sampling_rate}),
       traces: (.traces | {enabled, head_sampling_rate})}' > public-settings.json

gh run view "$run_id" -R TogetherWeOwn/two-bot-next --job "$job_id" --attempt 1 --log |
  python3 scripts/music_launch_receipt.py \
    --run-id "$run_id" --job-id "$job_id" --sha "$music_sha" \
    --public-settings public-settings.json > music-launch-receipt.json
```

If `gh run view --log` labels either step `UNKNOWN STEP`, retry with a current
GitHub CLI. If the labels are still missing, copy the two proof lines from
their named steps in the job page into the tab-separated format shown in the
[deploy fixture](../scripts/fixtures/music-launch/deploy.txt) and feed that file
to the receipt command.

Keep the generated JSON and UTC public settings capture time. The receipt
command reads local input and emits only the version IDs, source SHA, job link,
settings and correlation fields.

### Join an expired playback card to Logs and Traces

During the live Music watch, click an expired playback card and note the UTC
time. The refusal is plain text without a `Ref:`, so read the `request_id` of the
`music_interaction_refused` entry in the public Worker Logs for that press. Pass
that value as `--card-ref` when generating the receipt. The script fills in
lookup fields from the supplied reference. Record the actual matches from the
live watch alongside the receipt.

| Evidence | Field to record |
| --- | --- |
| Discord refusal | The press time, and the 26-character `request_id` of its log entry |
| Worker response captured by the signed fixture | The matching `x-request-id` |
| Public Worker Logs | `event = music_interaction_refused` and `request_id = <Ref>` |
| Public Worker Traces | Ray ID and sampled trace ID from the matching invocation |
| Public Worker Logs on relay failure | `event = music_followup_failed` and the same `request_id`, when emitted |

For a Ray-derived reference, remove `RAY0000000` and lowercase the 16 hex
digits to get the Ray ID. Otherwise use the invocation's Ray ID from the
matched log. Filter to the public Worker and launch window. At 10% trace
sampling, repeat with another expired-card press if the first request has no
trace. Record the reference for the press that appears in both sinks. Retain
the IDs and UTC window with the receipt. Keep Discord webhook URLs, raw
interaction payloads and raw span attributes out of the evidence.

### Reproduce with sanitized fixtures

The offline example uses synthetic deploy lines and public settings with the
request ID from the [signed relay fixture](../wrangler/test/music-interactions.test.ts).
That fixture uses a supplied request ID, so the example emits a null Ray ID.
CI runs the Python fixture tests in its offline soak evidence check.

```sh
fixture=scripts/fixtures/music-launch
python3 scripts/music_launch_receipt.py \
  --run-id 42 --job-id 43 --sha aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa \
  --public-settings "$fixture/public-settings.json" \
  --card-ref 01ARZ3NDEKTSV4RRFFQ69G5FAV < "$fixture/deploy.txt"
python3 scripts/test_music_launch_soak_evidence.py
```

## Music start-to-audio

The Music player starts a monotonic timer when a track becomes current. The
timer includes voice setup when needed, music service stream startup and encoding.
Queue wait and container boot before acceptance are outside this interval.
Previous starts a new play. Seek keeps the current play and its original
acceptance time. Time spent paused before the first send counts toward latency.
The first successful encrypted Opus send records one latency. A skip, stop or
other end before the first send records one startup failure. Ending silence
and subsequent frames add no samples. These events work with scrobbling off
and carry only the event name, outcome and, on success, milliseconds.

For the first live Music release, collect the production Music container's
JSON log lines for the serving build during the genuine music service playback
window. Use the complete window so the failure count is meaningful. This
query reports nearest-rank p50 and p95 from successful first sends.

```sh
jq -s '
  def percentile($p):
    if length == 0 then null else .[((length * $p / 100) | ceil) - 1] end;
  map(.fields | select(.event == "music_start_to_audio")) as $events
  | [$events[] | select(.outcome == "sent") | .start_to_audio_ms] | sort
  | {samples: length, p50_ms: percentile(50), p95_ms: percentile(95),
     failures: ([$events[] | select(.outcome == "failed")] | length)}
' music-container.jsonl
```

The protected Music staging workflow qualifies this timing with its synthetic
FLAC player. The existing epoch-checked receipt reports `start_to_audio_ms`
and the workflow summary reports the same percentiles and failure count.
The transport gate tracks missing or invalid receipt evidence as unmeasured.
Synthetic results establish staging evidence. Record the production log
aggregate from the live music release window for launch evidence.

## Command counts

Query `two_bot_command_production` or `two_bot_command_staging`. Blobs 1–5
carry command, kind, outcome, error class and latency bucket. Count with
`SUM(double1 * _sample_interval)`. Custom names use `other`; batches can group
excess series into an `overflow` row. The tracked cadence and 96-row cap allow
up to 8.6M writes in a 31-day cycle across both environments.
[Analytics Engine pricing](https://developers.cloudflare.com/analytics/analytics-engine/pricing/)

The DO records a batch receipt before writing points to avoid duplicate counts.
A crash can lose in-memory or partly written batches. Use the structured log
reference to find an individual interaction.

## Log retention for postmortems

Postmortems query Workers Logs directly; no separate log export exists.
Both named environments keep Worker, Durable Object, and container logs for
seven days on the Workers Paid plan. Seven days is the Cloudflare-side
maximum, so an incident's log window must be captured — queries plus the
quoted lines — in the incident record within that week; it cannot be
re-queried later. Sources: the Workers Logs
[limits](https://developers.cloudflare.com/workers/observability/logs/workers-logs/#limits)
and [pricing](https://developers.cloudflare.com/workers/observability/logs/workers-logs/#pricing)
tables, and the [dataset retention table](https://developers.cloudflare.com/observability/logs/datasets/)
(workers and containers: 7 days). From December 1, 2026 Workers Logs moves to
[Observability pricing](https://developers.cloudflare.com/observability/pricing/).
The former 20 million events per month is a planning reference. Cloudflare
now meters logs and spans together by uncompressed bytes, with 50 GB of
ingestion and 10 GB-month of storage included per billing cycle on Paid.
Allow about 6 GB of monthly ingestion for both bot environments together.
Check account-wide **Billable Usage** for ingestion and storage before
promotion. Measure the bot Workers and Container after 24 hours and record
GB/day in the project release log. If volume exceeds the planned share,
reduce verbose log fields first. Keep command error counts in Analytics
Engine independent of trace sampling.

No Logpush job or Tail Worker export is planned: the October 2026 production
postmortem was written from same-day log queries plus deploy run receipts, and every
signal in this runbook (alert to log window to build SHA to change) resolves
within days of the incident. Revisit only on a concrete trigger: a postmortem
that misses its log window, a compliance rule that needs longer retention, or
a Cloudflare pricing change that moves the seven-day default.

## From an alert to the responsible change

1. Record the alert's environment, rule/class, timestamp, and runbook link. Do
   not copy webhook URLs, bearer values, member identifiers, message content,
   database URLs, request headers, or raw remote error bodies into the incident.
2. Open the corresponding Cloudflare Workers Observability logs for the
   environment and time window. Filter `container_gateway_failure` and
   `metrics_alert` lines by `release` (the deployed git SHA) to scope errors
   to that release. Group gateway failures by `class`; group metrics alerts by
   the alert rule in `content`. Error-class grouping applies to metrics alerts
   only when `content` includes a validated last error class, as with
   `job_consecutive_failures`. For Container failures, use the `containers`
   dataset or the dashboard's Container logs; do not rely on the
   Wrangler `logs` tail to show Rust stdout.
3. Read `/readyz` and, when authorized, the read-only `/ops/gateway` summary.
   Capture `build_revision` and `build_id` from the response. Never treat the
   Worker version ID as the Git SHA.
4. In GitHub, compare the observed `build_revision` with the `deploy-production`
   run (production) or the `deploy-preview` run (staging preview) for that
   exact SHA. The run summary records the SHA and old/new Worker version. Open
   the commit's PR list / commit details to identify the merged change; inspect
   the deployment's exact commit, not merely the newest `main` commit.
5. Compare the last known-good build and the first failing observation. A
   rollback candidate must be a known-good Worker-version/image pair compatible
   with the current schema. Production rollback is a gated action; do not use a
   manual Wrangler deploy or image switch.
6. Record the exact SHA, deployment run, evidence time range, bounded
   `error_class`/failure class, and recovery proof. Keep raw logs in their
   authorized Cloudflare location and link to the relevant dashboard/query from
   the private incident record rather than copying sensitive log contents.

## Gateway failures and SQLSTATE

`gateway_checkpoint_failures` fires on an increase in the checkpoint-failure
counter between metric samples. `gateway_unpaired_disconnect` detects a
sustained disconnect without RESUMED or fresh READY. `rest_5xx_rate` fires when
Discord 5xx responses exceed 10% of REST requests in a window. Read the class
and failed step from the Container's structured `gateway_failed` log line,
which carries `failed_step` and the sanitized `error_code`. The Worker re-emits
the same phase, class, failed step and SQLSTATE code in its
`container_gateway_failure` event plus the `release`/`worker_version` tags, and
`/readyz` serves the step plus the code in
`gateway_failure.failed_step`/`error_code` alongside the phase/class. SQL
errors are never emitted verbatim. A PostgreSQL SQLSTATE code appears only when
the producer explicitly extracts it; do not infer one from a generic
`database` class. A missing grant (`42501`) or missing table (`42P01`) is a
deployment/schema/ACL issue for the authorized Operator,
not something to repair with a production query or restart.

Every alert message and alert log line carries the container build revision and
a log-query link (`Build: <sha>` + `Logs: <url>` via `alertContextSuffix`,
`wrangler/src/alert-rules.ts:311-320`; `unknown` when the `/readyz` probe
failed); a crash-loop or unhandled exception surfaces as a sustained
`/readyz` red, which alerts after the readiness threshold below.

If `/readyz` remains red, the Worker/DO readiness transition alerts after its
configured consecutive-failure threshold (default approximately two minutes
at the 60-second keepalive cadence). A missing/invalid metrics scrape preserves
existing firing state and does not count as recovery. See the detailed rule
definitions and their alert-response sections in
[the operations runbook](runbook.md#metrics-alerts) and
[metrics reference](metrics.md#off-container-scrape-and-alert-rules).

## Raid staff-alert delivery (inspection only)

This section describes code paths, not live configuration. It authorizes
read-only inspection only: no activation, no replay of old alerts, no
permission, channel, tuning or runtime changes.

- Boot value versus stored override. The Container boots from the forwarded
  `DISCORD_STAFF_ALERT_CHANNEL_ID` deployment value; the settings store then
  wins per observation for the hot keys (`StoreSettings::apply_refresh` in
  `crates/bot/src/raid_runtime.rs`, `SETTING_KEYS`). A stored row moves the next
  observation after refresh, and deleting the row hands the key back to the
  boot value. A failed refresh keeps the last outcome, including refusal.
  Present malformed numbers or staff channels refuse the observation before
  updating the watch or proposing an alert. `raid_tuning_refused` logs only the
  key at error level on entry or a changed refused key, not once per join;
  recovery requires a valid read. Missing/empty/whitespace keys retain defaults
  and an absent channel remains log-only. The first valid read after start or
  refusal logs `raid_watch_enabled` with the target in force (reached via
  `RaidWorker::handle`; `start`/`start_from_env` log nothing) — a quiet guild
  logs nothing from the raid worker until a join arrives. A channel-only change
  between valid settings does not log `raid_watch_enabled` again. A hot
  change to the channel (set, change or delete) is logged separately by the
  settings poll job within one 15 s poll: `settings_applied` (key names only)
  plus `setting_changed` with `key=DISCORD_STAFF_ALERT_CHANNEL_ID`,
  `guild_id`, `from` and `to` (`crates/bot/src/settings_jobs.rs`).
  Search for that line to see when an override or delete took effect; fall
  back to the settings-store row for the live value only if the log line is
  unavailable.
- Delivery requirements. Every post needs all three: a usable channel value
  (`RaidSettings::try_from_vars` refuses malformed nonempty channels), a guild text
  channel the bot can View and Send in (`MemberAccess::load` plus
  `permits(channel, true)`), and `MentionPolicy::None` with empty allowed
  mentions — a proposal asking for anything else is refused
  (`raid_alert_refused`) rather than widened (`RaidDelivery::announce`).
  No identifier or credential is ever needed to check these: read the log
  lines, not the values.
- Evidence map (raid alerts; join risk shares the staff channel and the
  `Delivery` enum under `join_risk_*` strings). Search logs for these exact
  strings: `raid_alert` is the log-first proposal (always emitted, even when
  nothing is posted — an unset staff channel logs only this line and no
  delivery-status line, `RaidDelivery::announce`);
  `raid_alert_posted` means `Delivery::Posted`; `raid_alert_undeliverable`
  means the channel is missing, not text, or View/Send was refused
  (`Delivery::Undeliverable`); `raid_alert_post_failed` means delivery failed
  (`Delivery::Failed`: failed bot-identity lookup, failed member/permission
  read — so an unproven permission reports as post_failed, not
  undeliverable — the 12 s delivery timeout, or a failed send,
  `RaidDelivery::post_staff_message` and `post`). Join-risk equivalents are
  `join_risk_posted`, `join_risk_undeliverable`, `join_risk_post_failed` and
  `join_risk_refused` (`JoinRiskWorker::handle`). Each ERROR site carries a
  stable `error_class` matching its message stem, including the log-first
  `raid_alert` and `join_risk_evidence` proposals. The
  proposal consumes the cooldown, so a missing channel, a refusal and a
  failed send are all logged and never retried — do not re-post, replay or
  "fix" them into a second send.
- Restart semantics. Restarting clears the volatile `RaidWatch` (window,
  repeat and cooldown), because one worker owns it in memory. That resets
  future detection; it does not repair, re-deliver or erase an old alert,
  whose evidence stays in the logs.
- Gates stay. Join risk still builds only under exact `TWO_ANTI_NUKE=1` on
  the staging guild, with dry-run default, armed-only removals and
  session-mode refusal of armed containment. Nothing
  here relaxes anti-nuke, staging or session fences.

## Raid and join-risk queue drops

`two_bot_raid_dropped_joins_total{reason}` and
`two_bot_join_risk_dropped_joins_total{reason}` count each join the respective
observer could not enqueue. The only reasons are `queue_full` and
`queue_closed`; all four series render zero before the first drop and reset
on process restart. Queue saturation still drops without waiting and logs a
warning. A closed queue additionally logs ERROR with `error_class` equal to
`raid_queue_closed` or `join_risk_queue_closed`. It means the receiver is gone,
not merely busy; correlate the same build's worker lifecycle and
`raid_watch_failed` / `join_risk_failed` logs before considering a repair.

The gateway has already recorded the join before calling these observers: a
drop means missing raid observation or risk scoring, not lost gateway
persistence. Compare counters across scrapes of the same process and inspect
the corresponding Container log window. Existing raid and join-risk ERROR
sites carry a fixed `error_class` matching their message stem, including
`raid_alert` and `join_risk_evidence` (log-first evidence, not proof a post
failed). Tuning refusals still log ERROR only on state changes. Record bounded
classes, timestamps and build revision, not member IDs or raw error details.
No new alert rule, retry, tuning or delivery change is introduced. Do not
replay joins to repair a missed alert; configuration and restart actions keep
their existing gates. See [staff-alert delivery](#raid-staff-alert-delivery-inspection-only).

## Ticket lifecycle signals

When a ticket vanishes or a member is stuck on Creating, start with the
`ticket_lifecycle` container lines (one per retire, abandon, purge and
successful staff-button claim/close executed through the button path, with
`ticket_id`, `prior_status` and a fixed-vocabulary `cause`) and the
`two_bot_ticket_lifecycle_total{event,outcome}` counter, then the
`ticket recovery deferred` / `ticket action incomplete` warns, which cite
the action, ticket and status. The series, labels and causes are listed in
[metrics.md](metrics.md). No
alert rule consumes this family yet; read the samples directly from the
container exposition.

## Voice boot-setting refusal

If the gateway logs `voice HTTP setup failed`, look earlier in the same
Container boot window for `temp-voice boot setting invalid; refusing voice
runtime` at WARN. Match the JSON `message` field, not `msg`. Its `key` names
the exact fixed environment key to inspect; `reason` is always
`invalid_value`. The log intentionally contains no configured value, raw
parser error, token, channel/member list or synthetic identity input.

The first invalid setting wins: protected channels (lobby, generator,
category, protected list), generator, empty-room grace, then synthetic humans.
The generator key is already checked during protection. Later invalid keys
are not reported until the earlier refusal is corrected. See the
[event catalog](observability-event-catalog.md#voice-structured-fields-gateway-sink-adjacent)
for the complete key list and field shape.

Record the build revision, boot timestamp, fixed key and reason only. Have
the authorized configuration executor inspect that one setting privately
against its existing contract; use the normal configuration/restart gates
for any correction. Do not dump environment values or paste lists into an
incident. This runbook does not authorize a live setting change or restart.
The runtime still refuses setup with `InvalidRequest`; process health alone
is not evidence that voice initialized. Absent, blank and valid settings do
not emit this diagnostic. Do not confuse it with `temp-voice admission
setting invalid; using default`: admission knobs remain nonfatal and fall
back per knob without refusing voice setup.

## Request-id correlation

One `request_id` joins the Worker, Durable Object, container and queued-work
logs for a single flow. The Worker stamps `x-request-id` on enabled
`/internal/actions` and `/hooks/twitch` ingress requests and on `/health` and
`/readyz` container probes (honoring a valid inbound 26-char Crockford value,
else minting one). The DO forwards it to the container, and the container
receivers honor the same shape for their request spans, refusal envelopes and
queued follow-up tasks. Anything else in that header (bearer tokens, URLs, free text, or a
missing header) mints a fresh id and is never logged as one. Every container
log line also carries `build_sha` and `release` (the image's git SHA,
`"unknown"` for local builds). Log lines carry the route (`http.request.path`
on request spans, allowlisted) or job (`job` on periodic-job lines) where one
applies, and `error_class` on failure lines.

To trace one id across all hops, reuse the same `x-request-id` for two
staging requests: a malformed one (refused at the Worker edge) and a
well-shaped one with a bogus signature (forwarded Worker -> DO -> container,
refused by the container). Each hop logs only refusals, so the two requests
together put one id in every system without needing a signing secret:

```sh
RID=01ARZ3NDEKTSV4RRFFQ69G5FAV  # any 26-char Crockford id you mint
BASE="https://<staging-worker>/internal/actions"
curl -X POST "$BASE" -H "x-request-id: $RID" \
  -H "content-type: text/plain" -d '{}'
curl -X POST "$BASE" -H "x-request-id: $RID" \
  -H "content-type: application/json" \
  -H "x-two-key-id: probe" -H "x-two-timestamp: 1790000000" \
  -H "x-two-nonce: probe-nonce-0001" \
  -H "x-two-signature: sha256=0000000000000000000000000000000000000000000000000000000000000000" \
  -d '{"action":"announcement.post"}'
```

Then filter Workers Logs for `$RID` (the Worker's `internal_actions_ingress`
refusal) and the `containers` dataset for `$RID` (the container's
`internal action refused` line); both refusal envelopes echo the same id in
`request_id`. The container leg is reachable only through the DO forward, so
its line proves the Worker -> DO -> container header path. The same header
rides public probes (`/health`, `/readyz`) into the container request span.
Queued follow-up tasks inherit the request span, so their lines carry the
same id. Scheduled keepalive ticks and periodic jobs carry their own minted
ids: they join to themselves, not to an inbound request.

## Known coverage limits

These are deliberate, visible limits of the current implementation; do not
claim them as shipped acceptance:

- Worker/DO request-span and dispatch lines (`internal_actions_ingress`,
  `eventsub_ingress`) carry `release` (the container Git SHA, deploy-stamped
  on the Worker edge and probe-read on the DO relay, `"unknown"` when neither
  has a SHA yet) and the stable `log_url` above; the Worker version ID is
  still distinct from the Git SHA and is never used as one. Join an edge
  refusal to the container's `build_sha`/`release` lines via `request_id`.
  Correlate other Worker/DO activity via the procedure above.
- Release-tagged error grouping is provided by Workers Logs, not an external
  error-tracking service. Every `container_gateway_failure` and `metrics_alert`
  line carries `release` (the container git SHA) and `worker_version` plus the
  `failed_step`/`error_code`/`build_revision`/`log_url` detail. Filter a deploy
  window by `release`; group gateway failures by `class` and metrics alerts by
  the alert rule in `content`. A last error class is available only when
  metrics-alert `content` includes a validated one.
- The five-minute user-flow synthetic (`synthetic-user-flow` workflow, see
  [synthetic-user-flow](synthetic-user-flow.md)) defines staging and passive
  production probes, with one alert after two consecutive failures and one
  recovery message per incident. Production remains read-only and never blocks
  a deploy. The workflow's `force_fail` input exercises staging only; do not
  claim live schedule or alert delivery until the operator bindings and matching
  run/artifact evidence have been independently verified.
- Error-rate detection is installed: `rest_5xx_rate` pages when 5xx exceed 10%
  of Discord REST requests between keepalive samples (minimum 10 requests),
  with the rollback evaluation in [Alert: REST 5xx](runbook.md#alert-rest-5xx).
  The canary gate helper `evaluatePromotionGate` (in
  `wrangler/src/alert-rules.ts`) fails a promotion stage only on that 5xx
  firing; a 429-only burst passes. The staging `deploy` job invokes it in the
  `error_rate_gate` step (`wrangler/scripts/promotion-error-gate.mjs`), and a
  fail verdict fails the stage so the existing auto-rollback restores the
  recorded pre-promote snapshot. Coverage limits, stated plainly: live
  enforcement needs the `STAGING_METRICS_SCRAPE_TOKEN` secret, which is not
  provisioned yet — without it the step records a skip (never a silent pass).
  Until then, the `inject_error_rate_spike` dispatch input judges a rehearsal
  5xx firing to prove the fail-to-rollback chain with no traffic. Do not claim
  live 5xx enforcement on staging until a run shows a `live` verdict of `pass`
  with `rest_requests >= 10` in `error-rate-gate.json`: a quieter window
  records `insufficient_data` (exit 0 with a warning), which proves nothing
  and must never be read as a healthy pass. Traffic between container boot
  and the first scrape lands in the baseline and is not judged; only requests
  between the two scrapes count. Production runs the same gate at the end of
  the `production` job against live production `/ops/metrics` (evidence
  `production-error-rate-gate.json`), failing the stage into the same
  auto-rollback; live enforcement needs the `PRODUCTION_METRICS_SCRAPE_TOKEN`
  secret, else a recorded skip. Production has no drill input, guard binding
  or rehearsal flag. The [on-demand staging proof](production-deploy.md)
  exercises automatic rollback on staging only; a failed proof opens an incident.

## Promotion gate failure codes

The promotion error-rate gate (`wrangler/scripts/promotion-error-gate.mjs`)
fences its scrape destination to the configured staging/production Worker
origins and fails closed with a stable code, a fixed next action and a JSON
error receipt (`verdict: "error"`) when it cannot judge. The closed code
vocabulary:

- `usage_error` — bad flags; check the gate flags with `--help` and retry. Exit 2.
- `invalid_metrics_origin` — `--metrics-url` is not a bare `https://` Worker
  origin from the configured identities; fix the origin and retry. Exit 2.
- `invalid_timeout` — `--scrape-timeout-seconds` is not a finite positive
  value within the supported timer range; fix the value and retry. Exit 2.
- `redirect_refused` — the scrape refused a redirect; the bearer is never
  followed across redirects. Verify direct `/ops/metrics` and retry. Exit 1.
- `auth_failed` — the Worker refused the scrape credentials (401/403);
  verify the token is current and retry. Exit 1.
- `transport_failed` — the scrape transport failed after 3 attempts; verify
  the Worker is reachable and retry. Exit 1.
- `decode_failed` — the exposition could not be decoded; verify valid output
  at `/ops/metrics` and retry. Exit 1.

Receipts and console text never carry remote bodies, URL credentials, the
bearer or exception messages. Offline rehearsal (no network, no token):

```sh
node wrangler/scripts/promotion-error-gate.mjs --metrics-url https://two-bot-next-staging.5150.workers.dev --evidence /tmp/gate-evidence.json --rehearsal-firing '[]'
```

For the full health, metrics, and rollback procedures, see the
[operations runbook](runbook.md), [metrics reference](metrics.md), and
[production deployment guide](production-deploy.md).
