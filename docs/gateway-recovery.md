# Gateway restart recovery (S5)

The single-guild, single-shard runner requires `DATABASE_URL` and `GUILD_ID` when a Discord token is configured. Without a token, health-only boot is unchanged. Database initialization or checkpoint failure leaves the gateway unready; it never silently falls back to an in-memory store. No bot token is stored in Postgres or printed in recovery logs.

## Checkpoint contract

Migration `0320_gateway_sessions.sql` is embedded in the existing `crates/cutover/migrations` runner (the S6 migration location). `gateway_sessions` is keyed by `guild_id, shard_id`; `session_id`, `seq` and `resume_url` describe the last **committed** dispatch; `updated_at` is the last time that session was known alive (see item 2).

1. Boot loads the checkpoint and restores only the funnel's message milestones and first-voice marker from the existing `events` table.
2. A checkpoint at most 15 minutes old is offered to Twilight with both `ConfigBuilder::session` and `resume_url`. The 15-minute limit is a conservative local policy, not a Discord session lifetime guarantee. Every committed dispatch stamps `updated_at`; for the same session it keeps the newer of the saved and incoming stamps, so a dispatch received before a refresh and committed after it never moves the stamp backwards, while a replacement session keeps its own stamp. Presence updates advance reception without a commit, so in a quiet guild the durable stamp can age past 15 minutes while heartbeats keep the session alive. A heartbeat ACK therefore refreshes `updated_at` at most once per 5 minutes, but only on a connection Discord has accepted (a dispatch arrived after its IDENTIFY or RESUME) and only for the same session; the refresh never writes the sequence. A committed sequence that trails the live session by minutes was not resumable in production: on 2026-12-01 and 2026-12-02 Discord answered every production cold RESUME with opcode 9 `d: false` when presence updates had left the committed sequence minutes behind, while staging restarts from a sequence at most about 80 seconds old resumed. Discord does not document the rule. To keep that lag short, a heartbeat ACK on the accepted connection, after a skipped presence update, with no pending activity rows and no sequence gap since the last committing work, queues a cursor-only advance through the ordered writer, behind every dispatch received before it, with the same deadline and failure rules as a dispatch commit (item 7). The advance is one conditional `UPDATE` of the same session's `gateway_sessions` row to a higher sequence: it takes no funnel table or privacy lock, keeps the saved resume URL and never moves `updated_at` back. At most one advance is queued per 30 seconds of monotonic time (`CHECKPOINT_ADVANCE_AFTER_MS`, below Discord's heartbeat interval), so unsolicited ACKs cannot queue more writes. A SIGKILL or crash between a presence update and the next advance still offers the older sequence. A cooperative shutdown (SIGTERM) closes that gap: once the ordered writer has drained everything reception queued, with no writer error, the runner makes the same conditional advance once more to the newest skipped presence cursor that had no pending activity row and no sequence gap before it, and only when the writer actually applied that presence update and skipped none at or below it in that session (writer intake skips presence updates once Draining starts or after a transport generation change, and those must replay), keeping the cursor's reception stamp so a long-disconnected session never looks fresh, and the writer drops a queued heartbeat advance only when it skipped a presence update at or below that advance that no later durable commit has passed (Draining alone never drops a safe advance), bounded by 2 seconds and logged as `gateway_shutdown_cursor` with its `outcome`. A failure keeps the older checkpoint. The #2976 release (2026-12-03) still saw production refuse a cold RESUME 25 s after the old process exited, so the boot line `gateway_connecting` now records the offered `sequence` and `checkpoint_age_ms`. The old process never sends a close frame: Twilight 0.18's `Shard` and tokio-websockets have no `Drop` that sends one, the shutdown path never calls `Shard::close`, and staging resumed after the same SIGTERM path with gaps of up to 107 s. A `shard_closed code=1000` right after a boot RESUME is Twilight's own close on opcode 9 `d: false`, not Discord's. Best-effort presence analytics rows (`event_capture`) queued but not yet flushed when the process dies after an advance are not replayed; ordered member effects and buffered activity are. A restart then offers a RESUME instead of discarding the session; whether the dispatches sent while the process was down replay depends on Discord accepting it. A committed heartbeat advance starts the same five-minute freshness interval as a successful refresh. The refresh is one conditional `UPDATE` in its own transaction, run by a separate task that never enters the ordered dispatch queue, so it cannot take a backlog slot; it can briefly hold the row a writer commit needs, bounded by its 1-second statement timeout and commit deadline. It runs on the feature pool, never the writer's single connection; server-side `lock_timeout` 500 ms, `statement_timeout` 1 s and `idle_in_transaction_session_timeout` 2 s bound how long it can hold or wait for the row, and COMMIT is sent only before a 1-second deadline, so a cancelled or late refresh rolls back. The refresh owns its pooled connection for the whole transaction: a failure, an expired deadline or a cancelled future detaches the connection and drops its socket instead of returning it to the pool, so a COMMIT SQLx had buffered is never flushed late. As with dispatch commits (item 7), a COMMIT already sent when the deadline passes has an unknown outcome, reported to the caller as `TouchError::commit_unknown`. It sits outside the readiness and fatal-deadline rules: a failed or expired refresh (logged as `gateway_checkpoint_touch_failed` with `reason=database`, or `reason=commit_unknown` once COMMIT may have been sent) risks only one fresh IDENTIFY. A refresh that certainly changed nothing retries on the next heartbeat ACK; one whose outcome is unknown counts against the five-minute interval like an acknowledged refresh. The interval runs on monotonic time and is seeded at boot from the age of the saved stamp (a future-dated stamp counts as fresh). The shard runner owns the refresh task: on shutdown it stops admitting refreshes, cancels the one in flight and joins it before the shutdown cursor commit, so none starts or outlives the drained shard. Expired, future-dated, incomplete, or inadmissible endpoint state is removed before IDENTIFY. Default admission retains only validated secure Discord endpoints. Only an independently checked literal-loopback bootstrap override admits literal-loopback saved endpoints; saved data cannot enable that mode.
3. The pipeline stages funnel rows and activity updates in `GatewayFunnelBuffer`. One PostgreSQL transaction commits the rows, members projection, activity and sequence. Migrations `0503` and `0504` let the funnel-only checkpoint statement acquire the privacy locks, apply the effects and journal them together. The client sends COMMIT after the statement succeeds, so a process killed mid-write leaves no commit for PostgreSQL to execute. Legacy idempotency keys, including voice-channel suffixes, arbitrate event insertion.
4. Dispatches at or below the committed sequence in the same session are ignored **before** entering the pipeline. A new session can reset its sequence. Raw packet access lets unrecognized dispatch types advance a no-op checkpoint without losing ordering.
5. Opcode 9 with `d: false` clears durable state; Twilight reconnects and IDENTIFYs. With `d: true`, the checkpoint remains available for a RESUME retry. Gateway close codes 4007 (invalid sequence) and 4009 (expired session) also clear the checkpoint and reconstruct a fresh shard for IDENTIFY: Twilight 0.18.0 does not clear its session for gateway-initiated closes. READY and RESUMED both mark readiness only after the dispatch commits.
6. If the saved endpoint fails, Twilight clears its URL but may successfully RESUME at the bootstrap endpoint. Since RESUMED carries no new URL, checkpointing retains the last committed READY URL only when the active session ID still matches. A new session must supply its own READY URL. Builders and the shared transactional writer apply the same explicit admission context. Invalid received or fallback URLs persist as an empty unusable sentinel without changing session, sequence, timestamp, effects, job identity or duplicate handling.
7. While the shard loop awaits any checkpoint read, clear or dispatch transaction, readiness is Starting (HTTP 503), not Connected. A **total** deadline includes pool acquisition, locks, every query and COMMIT: at most 5 seconds, reduced to one quarter of the latest HELLO heartbeat interval. Twilight heartbeats require shard polling, so SQL cannot remain pending across multiple heartbeat intervals. Timeout cancels the operation and terminates the runner for Container restart, rather than continuing with mutated in-memory pipeline state. A COMMIT acknowledgement timeout may have an unknown outcome; restart reads durable state, whose transaction still couples effects and sequence atomically. No promise is made that a timed-out COMMIT did not reach Postgres.
8. Parse, compression or database errors stop the runner rather than advancing past uncommitted effects. The entrypoint supervises the essential gateway task: any termination (including initialization failure, fatal stream end or panic) cancels HTTP and exits nonzero, allowing the Container supervisor to restart it. It cannot remain a health-200 zombie. After database recovery, a new process reconstructs the pipeline and shard from committed storage. No in-process credential retry/substitution is attempted. Twilight retains ownership of recoverable network reconnect attempts and heartbeats.

A crash before commit rolls the batch and checkpoint back together; a crash after commit resumes beyond that batch. Every dispatch is checkpointed, so shutdown does not need a separate best-effort snapshot of an uncommitted websocket sequence. The tests abort and recreate both shard and pipeline to simulate a Container restart.

The ordered worker can commit up to four contiguous funnel-only dispatches from the same session and transport generation. It takes only frames already queued and flushes at an empty queue, the cap, or the first incompatible frame. Work that can write community facts, award XP, run automod, or send voice and audit effects uses the solo path. A preparation failure stops the writer after it attempts to commit the prepared prefix. The group uses the shortest checkpoint timeout in that prefix and records its durable acknowledgements after COMMIT.

Open voice sessions are **never** restored. The existing pipeline drops them on READY and RESUMED (legacy `ShardReady`/`ShardResume`). This intentionally avoids outage-inflated durations. Twilight's channel/member cache is also cold after a process restart; this slice does not claim a fully restored cache or invite baseline. Facts, real leveling, REST side effects and invite fetching remain the existing S4/S6 seams; this transaction currently covers the S3 funnel, not arbitrary external side effects. Maintain one running shard owner per guild; overlapping independent deployments are not a supported recovery mechanism.

Fresh READY revokes `voice.snapshot` eligibility for every guild, including any READY omits. A full available GuildCreate restores eligibility; partial updates do not. An unavailable GuildCreate or a GuildDelete revokes it again. RESUMED preserves existing eligibility but does not make a cold guild eligible by itself. Ineligible guilds return retryable `discord_unavailable`, not a zero count.

### Voice accounting across lifecycle gaps

A guild-unavailable frame (including an unavailable `GuildCreate`) or permanent
`GuildDelete` discards that guild's measured starts and serial chains. A guild
`ChannelDelete` discards starts in that channel and their associated chains;
other channels and guilds keep their witnessed starts. READY/RESUMED still
invalidate every guild. A lifecycle write barrier waits for complete in-flight
voice/member effects before discarding state and updating the cache, so an
older join cannot put its start back after invalidation.

Invalidation writes no end/start rows, facts or XP. A returning guild roster
updates cache occupancy, not measured starts. A later real boundary is either
omitted (for example, server leave with no tracked start) or honestly unknown;
only a newly observed join can begin a new measured interval. Mute-only frames,
normal moves (end before start at one receipt time), and ordinary member leaves
keep their existing semantics. No room-management or reward-rate policy changes.

The offline `funnel_voice_lifecycle_acceptance` suite drives the real pipeline
with explicit timestamps and recording facts/leveling hooks. Its cache-only
control pins that the current Twilight resource configuration **retains** the
old channel after guild-unavailable, permanent-removal and channel-delete frames;
a subsequent null frame clears it. A returning available roster replaces the
guild's voice-membership index but can leave absent members' old state objects;
those objects cannot witness the old half of a fresh join/move. A missing index
and real null frames retain the existing READY unknown-end behavior. This proves
missing accounting invalidation, not an evicted-cache equal-null bug. Recordings prove funnel rows, facts and XP
hook inputs, not persisted rewards, live gateway ordering or installed behavior.
Internal pipeline unit tests additionally cover scoped chain retirement and an
in-flight join overlapping deletion. Deployment/acceptance evidence is separate.

## RSVP interaction scheduling (S4)

The shared executor resolves the current bot application and synchronizes the full guild command registry before polling the shard. This also covers a persisted-session boot that receives RESUMED without READY; failed registry sync prevents gateway readiness.

Each received RSVP/attendance interaction is routed and acknowledged immediately in a callback task, independently of earlier feature I/O. Only successful defers create an executable prepared command. The ordered dispatch loop consumes that preparation once, performs store effects, attempts the final ephemeral edit, then checkpoints; it never sends another callback for a prepared command. Refusals and failed acknowledgements cannot write. Committed duplicate dispatches are filtered before starting callback tasks.

Read-ahead retains at most 64 packets, including their acknowledgement tasks. Past capacity, or when the 20-second I/O or 30-second drain deadline elapses, the bounded dispatcher returns a fatal error (`dispatch backlog full`, `dispatch I/O deadline exceeded`, `dispatch drain deadline exceeded`) instead of silently dropping the active command or queued preparations; transport end likewise waits for the current operation to finish. This differs from the transactional checkpoint deadline above: Discord acknowledgement is an external effect that cannot be rolled back. Once capacity is reached, heartbeats and packets not yet received may be delayed; this is bounded buffering, not an unlimited admission or delivery guarantee. Effects remain serialized, so a slow command can delay later final replies even though their defers were timely.

Shared sticky/feed interactions start their existing detached dispatch at receipt as well, rather than waiting behind ordered RSVP completion. Their runtime still owns its defer-before-effects policy and final edit. The buffered packet records that dispatch has started, so queue consumption cannot send a second callback or repeat effects; RSVP names and registry publication stay excluded from this remaining-command path.

On a checkpoint error or timeout, readiness stays Starting and no new packets are admitted. Before returning the original error, the runner consumes the current and queued RSVP preparations in receipt order, completing only successfully acknowledged commands. It does not run buffered funnel events or advance any checkpoint past the failed transaction. This deliberately separates draining accepted external work from recovering the transactional funnel; retrying an uncertain checkpoint in-process would be unsafe.

Dispatch-worker failures use the same path: a failed leveling drain, a dropped interaction completion, or an invalid onboarding job is recorded, plus a committed interaction job without an ingress ticket (whose message says `; checkpoint committed` since the commit already holds the durable job), as a typed `InvalidArgument` error naming its stage (`; checkpoint unchanged`), the worker stops, accepted RSVP drains in receipt order, and the cursor stays unchanged. The runner surfaces that typed error rather than a bare "dispatch worker failed". Detached onboarding acknowledgements hold a drop-guard permit, so a panicking acknowledgement releases its ingress slot instead of leaking it toward capacity exhaustion.

These changes prevent scheduler-induced loss at backlog/deadline and recoverable checkpoint-error boundaries, not process-crash exactly-once delivery. RSVP store effects and Discord acknowledgements are not atomic with the gateway checkpoint, and no durable interaction inbox is introduced. A failed final edit never retries the already-executed command.

### Voice action queue: no enforced production pending cap

`ActionQueue::try_enqueue` is an opt-in API for future sheddable producers. It
refuses new work once a guild has 1,024 pending urgent + deferred actions, while
allowing a newer rename or respace to overwrite its same-kind pending entry
without allocating another slot or counting a refusal.

**That limit is not a production queue-memory bound.** All current production
producers still use the always-admit `enqueue` path to preserve accepted user
commands and room lifecycle writes. The actor inbox gate limits inbound bursts,
not cumulative production under a stalled drain. Wiring producers that can
safely handle refusal is future work; do not assume queue depth stops at 1,024
or that a zero overflow counter proves the drain is healthy. Inspect
`two_bot_voice_queue_pending` and `two_bot_voice_queue_oldest_age_seconds`
with the actor/REST stall signals when investigating accumulation.

## Force-fresh IDENTIFY (first production boot)

The age policy alone RESUMEs any checkpoint up to 15 minutes old. The first production boot must IDENTIFY with RESUME disabled, so an operator arms a one-shot directive instead of relying on checkpoint age. The Worker forwards no feature flags, so an environment toggle cannot do this.

- Migration 0321 adds `gateway_boot_directives`, keyed by `(guild_id, shard_id)` like `gateway_sessions`, with `armed_at`, `reason` and `consumed_at`. A row with `consumed_at IS NULL` is armed.
- At boot, `load_for_boot` locks the directive row (`FOR UPDATE`), reads the checkpoint and marks the directive consumed in ONE transaction. An armed directive yields `DiscardAndIdentify` whatever the checkpoint's age (`boot_action_with`). Without one, the age policy above is unchanged. Of two concurrent boot reads, exactly one consumes it; the other waits on the lock and sees nothing armed.
- The directive never deletes or rewrites `gateway_sessions`. The bot's existing discard path clears the checkpoint before IDENTIFY, and READY persists the new session as usual. The boot after that has no directive and RESUMEs normally.

Procedure, from an operator checkout (only the `two-bot` binary ships in the image). `TWO_DATABASE_URL` is the bot database the target Container uses; `GUILD_ID` is that Container's configured guild, and `--guild` must equal it:

```sh
# 1. Dry run (default): prints guild, shard 0, checkpoint age and directive; writes nothing.
cargo run -p two-bot-cutover --bin gateway-force-identify --locked -- --guild "$GUILD_ID"
# 2. Arm. The live guild also needs --allow-live-guild.
cargo run -p two-bot-cutover --bin gateway-force-identify --locked -- \
  --guild "$GUILD_ID" --apply --reason "first production boot" --allow-live-guild
# 3. Start the bot, then re-run the dry run: the directive shows "consumed at ...".
```

Then confirm the first READY: `/readyz` reports the gateway connected, and the dry run shows a checkpoint with a small age whose `seq` restarted below the value printed in step 1 (a new session counts from 1; a RESUME would continue above it). Re-arming after consumption arms a new one-shot; arming while one is pending leaves it unchanged (`already armed`).

Exit codes: 0 ok, 1 database failure (including a database without migration 0321; the CLI never runs migrations), 2 usage or refusal. A mismatched or unset `GUILD_ID`, a missing `--reason`, an unknown flag, or the live guild without `--allow-live-guild` all refuse before connecting.

Residual window: the directive is consumed when the boot read commits. If the process dies before the discard and READY are committed, a restart within 15 minutes could RESUME the old checkpoint. After every armed boot, run the dry run; if the directive is consumed but no new READY checkpoint was recorded, arm again before the next start.

## Reconnect timing entry points

`crates/bot/src/gateway_backoff.rs` separates the live receive loop's timing
choice from its timer effect:

- `reconnect_spread(seed, attempt)` calculates the deterministic, non-growing
  500 ms–1 s spread with no timer, network or database access.
- `wait_reconnect_spread(seed, attempt)` awaits that delay and returns the
  requested duration for logging. The receive loop in `gateway.rs` uses this
  wrapper; Twilight still owns connection backoff. In Twilight 0.18, the first
  connection attempt is immediate; subsequent failures still back off. The bot's
  bounded spread is unchanged.
- `reconnect_delay(policy, attempt)` is the separate, bounded exponential
  schedule for the test-only supervised runner, not the live receive loop.

Changes to this boundary need exact-head GitHub Actions coverage from the pure
`gateway_backoff::spread_tests` unit tests and the existing
`reconnect_spread_runtime_acceptance` and `reconnect_adoption_guard` integration
targets, not a routine local bounded-cache run. Together they check seeded draws
and extreme attempts, the actual awaited 500 ms–1 s timer, and receive-loop
adoption. Local execution remains limited to one failing test or crate under the
[focused reproduction policy](../CONTRIBUTING.md#focused-failure-reproduction-only).
Keep exact-head CI and independent review as gates; this seam does not enable
broader automation or retry authority.

## Passive release observations

Use the release watch's verified serving image and `/readyz` build identity
(`build_revision` and `build_id`) to bound the observation window to one
Container application and one deployed build. Save the sanitized JSON from
[`container_stdout_read.py`](startup-diagnostics.md#reading-container-stdout)
for that same window with `--contains` omitted. The offline validator reads
the saved packet on stdin.

```sh
python3 scripts/passive_gateway_evidence.py --service "$application_id" \
  --sha "$build_revision" --start "$window_start_utc" --end "$window_end_utc" \
  < sanitized-container-stdout.json
```

The window bounds are UTC seconds ending in `Z`, matching the readback's
`--end` and `--minutes`. Logs carry the full `build_sha`. For distinct images
built from the same commit, the release watch must establish which image served
throughout the supplied window before those logs can be attributed to it.

Successful `passive_gateway_summary.v1` output retains the verified capture
`window.start` and `window.end`, the source SHA, the verdict and signal counts.
The bounds use the packet's millisecond format with a zero fraction. Keep the
independent application and serving-image readback with the handoff. The
summary carries no application or image identity, and matching bounds cannot
distinguish different images that share the same revision and bounds.

`ready` records a committed READY after IDENTIFY. `gateway_resumed` records a
committed RESUMED that published readiness. These are historical gateway
readiness observations. `gateway_connecting.resume` records the planned boot
path. `shard_closed` and `gateway_reconnect_failed` record a close and a failed
reconnect attempt, respectively. Record each signal separately. A count of zero
or `not_observed` means the packet contains no matching observation. A cold
resume can commit without emitting `gateway_resumed` if it needs a fresh READY
to publish readiness. Several recovery paths can lead to IDENTIFY. The existing
logs leave the reason for that choice ambiguous.

Mixed builds, a foreign build, an unstamped signal event, and a stale window
or event return nonzero without signal counts. Filtered and possibly truncated
pages are also refused. Older captures need a fresh unfiltered readback of the
verified window because they lack the filter marker. Use shorter subwindows
within that interval when the readback fills a page. `no_build_events` means
the packet contains no stamped record for the verified build. This optional
summary has no release-gate wiring.

### Recording endpoint-policy evidence

Use the `gateway` signal on the existing
[execution card](production-deploy.md#watch-rows-one-per-finding-and-per-checkpoint).
Reference the full reviewed revision and its verified serving identity (build ID,
image digest, Container application and UTC window). The examples below are
synthetic. Each row can be recorded as its evidence becomes available.

| Evidence | Example observation and disposition |
|---|---|
| Gateway readiness | One planned IDENTIFY and one committed READY in the verified serving window. Record readiness as `observed` and deployed endpoint rejection as `unverified`. |
| Endpoint policy coverage | The existing release reviewer confirmed passing hosted endpoint-policy regressions on the revision bound to this exact artifact. Record `verified in hosted tests` with the run/job and reviewer references. Cite [#2075](https://github.com/TogetherWeOwn/two-bot-next/pull/2075) for the original coverage. Deployed endpoint rejection remains `unverified`. |
| Deployed endpoint rejection | If authorized passive evidence explicitly identifies a rejection on this exact serving build, record `observed` with the UTC observation time and redacted evidence reference. With absent, ambiguous or mismatched evidence, retain `unverified`. |

Keep endpoint values, session IDs and raw logs out of the execution card. Use
the existing release watch and reviewer process for these entries.

The boot receipt source is off by default. It emits a fixed event only when
`TWO_GATEWAY_RESUME_DENIAL_EVIDENCE=1` and an otherwise eligible saved session
with a nonempty endpoint was refused by the admission policy and discarded.
An empty endpoint, missing or expired checkpoint, forced IDENTIFY, and
transport or protocol failure do not produce this receipt. Only the JSON log
format carries it, with a constant message and the existing unscoped envelope.
Received endpoint decisions outside this boot path remain unavailable from
this receipt.

The same passive summarizer writes `passive_gateway_summary.v2` when it finds
that stamped event, with the earliest matching UTC event time at millisecond
precision in `endpoint_policy_refused_at`. It otherwise writes the existing
summary. The saved summary contains no endpoint, payload, token or member
identifier. Keep the source disabled until separate authorization to use it.

## Verification (test containers only)

The full suite and CI gates are GitHub Actions-owned. Push the PR branch and
record exact-head run/job links; keep the PR a draft while incomplete. The
commands below describe hosted-CI coverage, not a local checklist or controller
fallback. Local execution is only for one failing test or crate under the
[focused reproduction policy](../CONTRIBUTING.md#focused-failure-reproduction-only),
including guarded Boat for heavy focused work and no heavy raw-host fallback.
A refused cache lease is never permission to bypass admission.

```sh
# Ephemeral hosted CI only, not a shared-host CI mirror.
TWO_GATEWAY_TEST_DATABASE_URL=postgresql://agent_test@agent-testdb:5432/agent_test \
  cargo test -p two-bot --locked gateway_tests -- --ignored --test-threads=1
TWO_TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/postgres \
  cargo test -p two-bot-cutover --locked --test gateway_force_identify_cli
```

The nine opt-in tests cover stored-sequence RESUME after a new pipeline/shard, saved endpoint selection and failed-saved-endpoint fallback, no duplicate repeatable funnel row when replay uses a newly generated timestamp, opcode-9 and close-4007/4009 fallback to IDENTIFY, stale expiry, restored message ladder, monotonic sequence, session reset, and transaction rollback after a deliberately invalid row. An isolated-schema write-failure trigger proves that the service terminates on a failed funnel dispatch, leaves its checkpoint unchanged, and a recreated runner resumes from the committed sequence after recovery. An isolated advisory-lock test uses a 1000ms HELLO interval: readiness drops immediately, the complete transaction times out at 250ms before a whole heartbeat interval, checkpoint remains at sequence 1, and a recreated runner resumes at 1 and persists the missed dispatch exactly once. Unit tests cover total timeout, readiness while pending, successful restoration, and failure remaining unready. Four socket/task lifecycle tests also prove that error, stream termination and panic stop the health listener, and HTTP shutdown aborts the gateway task. Three more opt-in tests in `gateway_tests::force_identify` prove the directive: an armed boot IDENTIFYs over a fresh checkpoint and the next boot after READY RESUMEs, two concurrent boot reads consume it exactly once without changing the checkpoint, and arming keeps a pending directive and re-arms after consumption. `gateway_force_identify_cli` proves the CLI refusals exit 2 before connecting and, on a disposable agent-testdb database, that the dry run leaves both tables byte-identical and `--apply` arms once. These are local failure/restart simulations, not a deployed Container-supervisor drill.

Tests never consult runtime `DATABASE_URL`. Their dedicated URL is restricted to `agent-testdb` or the CI loopback Postgres service, database/user `agent_test`. Each test migrates its own generated schema and deletes only that schema. CI runs these tests explicitly against its service container.

The RSVP scheduling regressions use a real Twilight shard with mock websocket/REST listeners and the same isolated schemas. They delay the first live-event response by 3.2 seconds, deliver a second command during that wait, exceed the 64-packet backlog, and verify a timely second defer, ordered going/interested writes, two audits, two final edits and checkpoint drain. A second case holds an exclusive RSVP-table lock past the 30-second feature threshold and verifies both accepted commands still complete. A RESUMED-only startup must publish the full registry with exactly one attendance, RSVP and namespaced totals command; malformed/denied application lookups prevent publication and gateway startup. Committed replay sends no duplicate callback or store effect. The mixed-runtime regression delivers sticky and feed interactions behind the slow RSVP, asserting callbacks inside three seconds, one final edit each, and no duplicate dispatch at queue consumption or committed replay. Two more scenarios inject a checkpoint trigger failure or exclusive-table-lock timeout after both RSVP defers; both commands must finish with two audits and ordered final edits before the runner returns the error, while the checkpoint stays at 1 and queued funnel rows remain absent.

## Rollback

Rollback the binary to the prior approved image/commit; leave migrations 0320/0321 and the existing event rows intact. A binary without the directive read ignores `gateway_boot_directives`. The old S3 binary ignores `gateway_sessions` and identifies fresh. It is still the old in-memory S3 funnel, not a durable-store alternative. Do not delete or rotate credentials, drop shared tables, or apply a down migration. Redeploying the S5 binary after the rollback will either discard a stale checkpoint or let Discord reject it and IDENTIFY. A deployment/rollback drill is not performed by these tests, and production rollout remains a separate gate.

## Sources

- [Discord gateway resume and invalid sessions](https://docs.discord.com/developers/events/gateway#resuming): save READY's session and resume URL plus the latest dispatch sequence; `d: false` invalid-session requires a fresh IDENTIFY.
- [Discord gateway close codes](https://docs.discord.com/developers/topics/opcodes-and-status-codes#gateway-gateway-close-event-codes): 4007 and 4009 require reconnecting with a new session.
- [Tokio total timeout](https://docs.rs/tokio/1/tokio/time/fn.timeout.html): cancellation drops the wrapped future at deadline; async SQL yields so a lock/pool/query wait cannot run indefinitely. This is not a preemptive CPU deadline.
- [Tokio select cancellation](https://docs.rs/tokio/1/tokio/macro.select.html#cancellation-safety): observe the spawned gateway task alongside HTTP; gateway termination cancels the HTTP future. HTTP shutdown explicitly aborts the task.
- [Twilight 0.18.0 ConfigBuilder](https://docs.rs/twilight-gateway/0.18.0/twilight_gateway/struct.ConfigBuilder.html#method.session): a saved session attempts RESUME; `resume_url` must accompany it.
- [Twilight 0.18.0 Shard](https://docs.rs/twilight-gateway/0.18.0/twilight_gateway/struct.Shard.html): raw stream messages drive transport state. Pinned source `src/shard.rs` handles opcode 9 through RESUME/NORMAL close, clearing session and URL for the latter.
- [sqlx 0.9 transactions](https://docs.rs/sqlx/0.9.0/sqlx/struct.Transaction.html): execute via the underlying connection and commit only after all effects succeed; dropping an unfinished transaction rolls it back.
