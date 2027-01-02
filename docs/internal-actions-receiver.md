# Private internal-actions receiver

## Implementation and deployment boundary

**Direct-container support is not the shipped Worker capability set.** The
container source integrates an opt-in private `POST /internal/actions`
listener with the durable store, announcement executor, event-read,
voice-snapshot, event-mutation, settings, automations, moderation, membership and
channel-moderation executors, nonce-commit authentication capability and strict
receiver configuration. It supports `announcement.post`, the keyless `event.read`
(behind `TWO_INTERNAL_ALLOW_EVENT_READ`), the keyless `voice.snapshot`
(behind `TWO_INTERNAL_ALLOW_VOICE_SNAPSHOT`), `event.upsert` and `event.cancel`
(cancel behind `TWO_INTERNAL_ALLOW_EVENT_CANCEL`), `settings.get`/`settings.set`
(behind `TWO_INTERNAL_ALLOW_SETTINGS`), the automations pair
`automations.export` (keyless redacted read) / `automations.import` (claimed
transactional import), the restrictive member verbs `moderation.ban`,
`moderation.tempban`, `moderation.kick`, `moderation.warn` and
`moderation.timeout`, the membership pair (`role.assign` through the
allowlisted role-key map, `guild.add_member`
behind its own allowlist flag with a transient OAuth token), and the
channel-moderation verbs (`moderation.purge`, `moderation.slowmode`,
`moderation.lockdown`, `moderation.unlock`), regardless of the core action
catalogue's broader defaults. Every other verb stays refused by the per-effect
fences.
The public health/readiness/metrics router has no action route. The Worker
relays signed actions through the general staging ingress or the scoped Web
Jobs ingress below. Its general staging wiring forwards default-off gates for
`voice.move_member`, `leaderboard_opt_out` and `supporter_role.sync`.
Other optional gates and role targets stay absent. The ungated `announcement.post` and
`event.upsert` paths remain subject to receiver authentication, target validation
and durable execution fences; this is not evidence that either has run.
Adding secrets cannot enable unforwarded role/capability gates. Do not stage
those inputs to try to enable them. Widening forwarding requires a separate
reviewed change; direct-container configuration support is not rollout authority.

The `live.snapshot` boundary takes a committed nonce and a dedicated
signing-key scope for one guild before it looks up recovery state. A current,
fresh generation can return the complete v1 snapshot directly as JSON. The
guild owner advances the snapshot cut with each committed reservation.
After a failed reservation, reads stay unavailable until the owner rebuilds.
The Web hub requires a snapshot covering its highest observed sequence after
a gap. A cut expires 30 seconds after its observation and remains unavailable
while it exceeds the snapshot size limit.

The Worker relays the Web hub's signed `POST /internal/actions` for the Bot's `GUILD_ID`. Rust verifies it using `TWO_INTERNAL_LIVE_SNAPSHOT_KEY_ID` and `TWO_INTERNAL_LIVE_SNAPSHOT_SECRET`.
The `TwoBotContainer` adapter uses the existing ownership and staging-use
gate and reads from the running receiver's private port. The relay serves
validated direct v1 JSON up to 1 MiB with `Cache-Control: no-store`. With no
scope it refuses the request.
Offline tests call the adapter directly with a signed Web-shaped request and
an in-memory receiver peer. The Rust receiver tests exercise the mounted
handler's signature checks, durable replay prevention and guild recovery state.

Web currently uses `BOT_ENDPOINT_URL` for both snapshots and ordinary actions
at the same signed path. Ordinary actions keep their envelope. Snapshots require
bounded staging, both receiver switches and `TWO_INTERNAL_LIVE_SNAPSHOT_ENABLED=1`.
The relay's 2.25-second budget fits Web's 2.5-second deadline. [Web live qualification](https://github.com/TogetherWeOwn/two-web-next/issues/2705) covers outbound delivery and the Web-first rollout.

No signing key, secret custodian or export authority is supplied by this code.
Key creation and transfer into the website's staging secret store stay on HOLD
until separately approved and recorded. Never use the signing test fixture as a
runtime credential.

## Leaderboard preference write

Send a signed `POST /internal/actions` with `Idempotency-Key` and `{"action":"leaderboard_opt_out","guild_id":"…","discord_id":"…","opted_out":true}`.
Use canonical Discord ID strings. `guild_id` must match the receiver's `GUILD_ID`, and `discord_id` must identify the member authenticated by the signing caller.
`true` sets the website's hide at once. `false` is recorded, but only the next [full list](#leaderboard-hides-sync) removes the hide, because a late `false` could show a member who hid again. Discord, support and analytics hides are never touched.
The result echoes the original `opted_out` boolean. Retry with the same body, key and a fresh signed nonce.
For a guild a purge emptied here it is `{"opted_out":false,"skipped":"guild_purged"}` and nothing is stored, not even the key, so the member's ID does not come back. The website treats it as delivered.
Committed replays include `Idempotent-Replay: true`. A different valid body with the same caller and key returns `409 version_conflict`.

## Supporter role sync

Sign `{"action":"supporter_role.sync","guild_id":"…","discord_id":"…","intent_id":"…","present":true}` and send the same opaque intent ID in the `Idempotency-Key` header.
Use `present:false` to revoke. Supply canonical Discord ID strings. The approved caller must check entitlement and serialize updates for each member.
The bot checks the guild. Grants require live verification, and revokes can remove the role after verification is lost. The result is `{outcome:"unchanged"}` or `{outcome:"changed"}`.
Grants require an unmanaged role with permissions within the self-role allowlist. Discord enforces its role hierarchy for writes. Audit records omit member IDs.
Retry identical bytes with the original key and a fresh signed nonce. If the receiver returns `needs_reconciliation`, inspect Discord before creating another intent.

## Leaderboard hides sync

The website's 10-minute job sends every member who hides from leaderboards there:
`{"action":"leaderboard_hides.sync","guild_id":"…","as_of":"2026-12-01T00:00:00.000Z","member_ids":["…"]}`.
`as_of` is the website database time of the read. The bot replaces its website hides in one transaction and never touches the other sources. It needs no `Idempotency-Key`.
The result is `{"applied":true}` only when the bot stored this list. Otherwise `applied` is `false` and nothing changed:

- `"skipped":"superseded"` for a retry or a late delivery once the bot holds this list or a newer one for the guild. The website does not page.
- `"skipped":"guild_purged"` for a guild a purge emptied here, whatever the database serves now. The website logs `leaderboard_hides.guild_purged` and does not page or retry early.
- No `skipped` when `as_of` is more than a minute ahead or the database belongs to another guild. The website pages.

The bot decides under the row lock that a guild purge takes first, so a list either lands before the purge, which then deletes it, or is refused.
`/leaderboard` and `/rank` answer that they are unavailable until the website [confirms](bot-site-contract.md) that the stored list matches what its members have saved, so nobody is shown while a change is on its way.
Web Jobs scope always accepts this action. The general staging receiver accepts it with the `leaderboard_opt_out` gate.

## Web Jobs event sync ingress (default dark)

The Web Jobs `sync-event` queue uses `event.upsert` and `event.cancel`, and its
scheduled job uses `leaderboard_hides.sync`, at `POST /internal/actions`. The Worker uses `INTERNAL_ACTIONS_WEB_JOBS_KEY_ID`
from its environment config. Production uses `web-jobs-production-v1` and
staging uses `web-jobs-staging-v1`. Each environment needs an independently
generated `TWO_INTERNAL_WEB_JOBS_SECRET`, stored as a Worker secret containing
32 random bytes encoded as 64 lowercase hex characters. Both ends sign using
the hex string as-is. Missing or malformed credentials keep production dark.

The Worker and Durable Object require the configured key ID. Rust loads only
the dedicated key under the stable `web-jobs` caller, verifies HMAC on the
original bytes and commits the nonce before parsing or admitting effects. It
allows only external-event upserts, mapped-event cancels and the leaderboard
hides list, pinned to the deployment guild for mapping, audit and effects.

Installing the staging secret switches the route to Web Jobs scope for
qualification. Removing it restores the general staging gates. Set the bot's
HTTPS origin in `BOT_ENDPOINT_URL` and the matching `BOT_KEY_ID` and
`BOT_SHARED_SECRET` through the protected production release. A signed upsert
missing its event key refuses before Discord effects. The same nonce returns
`409 replayed`. Removing the production bot secret disables this ingress.

Outside a staging-use window staging refuses with `503`. While the
`staging` Environment secret `STAGING_WEB_JOBS_SECRET` is installed the general
staging receiver is off; remove it to restore the receiver.

## Staging ingress (default dark)

TOG-12980, with the security conditions C1-C10 of the CISO verdict on TOG-12979.
The general action catalog is available only through this staging ingress.

| Layer | Behavior |
| --- | --- |
| Gate | Worker var `INTERNAL_ACTIONS_INGRESS = "1"`, declared only under `[env.staging.vars]`, **and** the Operator's Worker secret `TWO_INTERNAL_ACTIONS` exactly `1`. Either one missing, or any other value, leaves the route absent: today's response, no container contact. `wrangler/scripts/check-env-bindings.py` fails a top-level or production declaration and any `TWO_INTERNAL_*` var in `wrangler.toml`. |
| Route | Exactly `POST /internal/actions`, no query string, no trailing slash. Everything else, including other methods, is today's behavior (404). |
| Request bounds | `application/json` (optionally `; charset=utf-8`), no `Content-Encoding`, body 1 byte to 2 MiB (413 over, declared or streamed); separate budgets below. Per-IP token bucket (burst 20, 1/s) and 8 concurrent requests per isolate answer 429 before the container is touched. |
| Headers | The forwarded-header table below is the allowlist, including validated/minted `x-request-id`. `Authorization`, `Cookie`, `X-Forwarded-*` and any caller-supplied deployment header are dropped. The Worker stamps `x-two-bot-deployment-id` itself for the DO ownership fence; it is not caller authentication. |
| Body | Forwarded byte for byte; the signature covers the raw bytes. Never re-serialized. |
| Fence | Forwarded only inside the Durable Object's ownership gate. A stale, fenced or missing deployment answers 503 `unavailable` and never reaches the container. |
| Startup | Public ingress never starts the container; probes and the keepalive do. While the container is not running the answer is 503 `unavailable`. |
| Answers | The receiver's JSON envelope is validated against the [relayed answer contract](#relayed-answer-contract) and projected: successes keep their action-specific result verbatim beside the correlated id (plus the optional top-level settings version), refusals keep their table status/code/retryability with the fixed message. Headers relayed are `Content-Type`, `Idempotent-Replay` and `Retry-After` only, `Cache-Control: no-store`. Any non-JSON, oversize, transport-failure, malformed, contradictory or unknown-code answer (including SDK startup text that embeds error messages) becomes the fixed `unavailable` envelope. Worker refusals use the same envelope with a fixed message. |
| Logs | Refusal events use exactly the scalar log fields below; not a success/access log for every request. Never raw header values, nonce, signature, body or query. The sole header-derived log value is the shape-validated correlation id. |

### Intake, forwarding and correlation

The Worker reads the inbound body within a separate 5-second budget before the
20-second forwarding budget begins. These are not a single whole-request limit.
The forwarding budget includes the DO/receiver round trip and bounded response
collection, not a fresh budget for each hop. A forwarding timeout can leave an
effect outcome unknown; cancellation is not proof that nothing happened.

| Phase | Budget (ms) | Starts | Status | Code | Retryable | Next action |
| --- | --- | --- | --- | --- | --- | --- |
| Intake | 5000 | Before forwarding | 408 | `request_timeout` | true | Retry same Idempotency-Key; fresh nonce/signature |
| Forwarding | 20000 | After body read | 504 | `upstream_timeout` | true | Unknown outcome: retry same Idempotency-Key; reconcile needs_reconciliation first |

Both timeouts use the fixed `request refused` message. Intake timeout contacts
no container. Honor `Retry-After` when present. For any uncertain outcome, keep
the same intent's `Idempotency-Key`, with a fresh timestamp/nonce/signature for
each attempt; never mint a new intent key to escape `in_progress` or
`needs_reconciliation`. The latter requires reconciliation before resubmission.
A response-read abort can instead become Worker `503 unavailable`; it is not
proof of no effect either (see [next actions](#relayed-answer-contract)).

| Forwarded header | Value policy |
| --- | --- |
| x-two-key-id | Required single printable ASCII token, no comma; at most 128 bytes |
| x-two-timestamp | Required single printable ASCII token, no comma; at most 15 bytes |
| x-two-nonce | Required single printable ASCII token, no comma; at most 32 bytes |
| x-two-signature | Required single printable ASCII token, no comma; at most 71 bytes |
| idempotency-key | Optional at ingress; when present a single printable ASCII token, no comma; at most 200 bytes. Receiver action rules still apply |
| content-type | Required accepted JSON media type; at most 128 bytes |
| x-request-id | Validated or minted; 26-character Crockford base32; correlation only, not identity |

A caller's generated-shape `x-request-id` is preserved; absent, malformed or
list-valued ids are replaced. It joins the forwarded request, response JSON
`request_id`, DO and receiver logs. Shape validation does not make it a trusted
caller identity or a deduplication key. Signing headers remain untrusted until
the receiver verifies HMAC and burns the nonce; ingress validation alone does
not authenticate them.

| Log field | Value / provenance |
| --- | --- |
| event | Fixed `internal_actions_ingress` |
| status | Worker-selected numeric refusal status |
| error_class | Fixed refusal code, never remote exception text |
| request_id | Validated/minted request correlation id, not authenticated identity |
| release | Worker-supplied container build SHA, normalized to 7–40 lowercase hex characters or `unknown`; never a caller deployment header |
| log_url | https://developers.cloudflare.com/workers/observability/logs/workers-logs/ |

`release` is container build correlation, not a Worker-version or caller claim;
`log_url` is the fixed public log-query guide, not a request URL or an
account-scoped log link. Neither exposes secrets. Missing build context uses
`unknown`; the caller cannot supply a release through request headers.

Authentication is unchanged: legacy v1 HMAC and a durable nonce burn at the
receiver. The ingress adds no bearer, key or second identity.

### Container wiring

These are the complete receiver inputs shipped by `containerEnvVars`
(`wrangler/src/index.ts`), **not** `FORWARDED_FLAGS`. They reach the container
only while `TWO_INTERNAL_ACTIONS` is exactly `1`:

| Name | Source |
| --- | --- |
| `TWO_INTERNAL_ACTIONS` | Worker secret, forwarded as `1` |
| `TWO_INTERNAL_BIND` | Worker constant `0.0.0.0:8091` (TOG-16851: the Containers port check and `containerFetch` cannot reach a loopback-only socket). An Operator-supplied value is ignored, so the bind can never become a public address. |
| `TWO_INTERNAL_CALLERS` | Worker secret, e.g. `web-staging:website-staging` |
| `TWO_INTERNAL_CONTAINER` | Worker constant `1`: the Worker sets it to mark the process as running inside the container network, where the wildcard bind is reachable only via `containerFetch` and the startup port check. That network is presumed private but unverified. The marker is a deployment claim, not a proof: the bot trusts it only because the Worker (not the Operator) sets it. A wildcard bind without exactly this marker is refused. |
| `TWO_INTERNAL_CHANNEL_KEYS` | Worker secret, e.g. `smoke-throwaway:<channel snowflake in the TWO Staging guild>` |
| `TWO_INTERNAL_KEYS` | Worker secret `web-staging:<64 hex>`; never a var, never logged |
| `TWO_INTERNAL_ALLOW_VOICE_MOVE` | Optional staging Worker secret. Forwarded only as exactly `1` with the private receiver enabled and `TWO_DEPLOY_ENV=staging`. The container repeats those checks at bind. Its wildcard listener also requires the private relay's per-request lease deadline. |
| `TWO_INTERNAL_ALLOW_LEADERBOARD_OPT_OUT` | Optional staging Worker secret. Forwarded only as exactly `1` with the private receiver enabled and `TWO_DEPLOY_ENV=staging`. An enabled receiver requires a valid `GUILD_ID`. |
| `TWO_INTERNAL_SUPPORTER_ROLE_SYNC` | Optional staging Worker secret. Unset or `0` is off. Supply `caller:verified-role-id:supporter-role-id` to enable for `GUILD_ID`. The caller must be in `TWO_INTERNAL_CALLERS`, and the two role IDs must be distinct. The Supporter role cannot be in the `role.assign` map. |

`NOT_FORWARDED` in `wrangler/src/container-env.ts` deliberately excludes the
following. Setting them as Worker secrets cannot change the container's
capabilities; this table is not an instruction to create or stage them.

| Not forwarded | Effect |
| --- | --- |
| `TWO_INTERNAL_ROLE_KEYS` | No allowlisted role target; `role.assign` refuses |
| `TWO_INTERNAL_ALLOW_ADD_MEMBER` | `guild.add_member` stays gated off |
| `TWO_INTERNAL_ALLOW_ATTENDANCE_READ` | Reserved gate is off by default; the receiver does not dispatch `event.attendance.read` even if the bot process flag is set |
| `TWO_INTERNAL_ALLOW_AUTOMATIONS` | Automation export/import stay gated off |
| `TWO_INTERNAL_ALLOW_AUTOMATIONS_OVERWRITE` | Automation overwrite stays gated off |
| `TWO_INTERNAL_ALLOW_EVENT_CANCEL` | `event.cancel` stays gated off |
| `TWO_INTERNAL_ALLOW_EVENT_READ` | `event.read` stays gated off |
| `TWO_INTERNAL_ALLOW_MEMBER_NOTIFY` | Reserved gate is not wired; notification actions remain unimplemented |
| `TWO_INTERNAL_ALLOW_MODERATION` | Member/channel moderation stay gated off, even with `TWO_MODERATION=1` |
| `TWO_INTERNAL_ALLOW_SETTINGS` | Settings get/set stay gated off |
| `TWO_INTERNAL_ALLOW_VOICE_SNAPSHOT` | `voice.snapshot` stays gated off |

Attaching the executor gives all signed verbs a five-second nonce deadline. The guild turn
ends at adapter settlement. The child holds capacity through the audit, with up to five
seconds beyond the wire deadline. An audit failure or timeout is logged as unconfirmed.
A caller can time out before the audit finishes, and a forced drain can interrupt it.

Fixed receiver port: **8091** (health stays on `BOT_PORT` 8080, and the two may
not be equal while the receiver is enabled). While enabled, 8091 joins the
container's startup port checks, so a sidecar that cannot reach the receiver
fails the start instead of reporting a half-working bot. TOG-16851: a
loopback-only socket is unreachable from the Containers port check and
`containerFetch`, so the Worker binds the wildcard and the bot accepts it only
with the `TWO_INTERNAL_CONTAINER` marker; other binds still pass
`assert_private_bind`.

### Staging self-move operator handoff

Use the existing protected staging window. Confirm the serving and rollback
identities and that the receiver can write terminal receipts with the
[voice receipt migration](../crates/cutover/migrations/0481_internal_voice_move_audit.sql)
applied. Keep fixture references, session material and raw observations in
the protected context. Record each owner's role, UTC observation time and
verdict against the same protected fixture reference. Use role labels such
as `Discord administrator` and `Ordinary member` in handoff summaries. Keep
account, guild, room and session identifiers and credentials out of summaries
and public records.

1. **Engineering and Discord custody.** Engineering confirms the protected
   designation of two distinct staging test accounts and their custodians.
   The Discord administrator attests to authority in the staging guild,
   confirms the ordinary member's guild membership, designates two distinct
   restricted guild-voice rooms in source A, destination B order, and records
   the original overwrites for restoration. The ordinary-member custodian
   confirms custody of the dedicated non-QA account, ordinary membership
   without Administrator privileges, and normal sign-in and control of the
   account's own voice joins and departure. Only the ordinary member is the
   move subject. Hand Bot Operations the protected `fixture` with
   `environment: "staging"`, `guildId`, `discordId` and `channelIds: [A, B]`.
   Put the account in A before denying its effective Connect there.
   At preflight it must still be in A, with Connect denied in A and allowed
   in B. The admin scopes a separate read-only `observer` to the fixture,
   including access to observe occupancy in either room and the permission
   facts needed to verify Connect. Its `readChannels`
   supplies `source` and `destination` at preflight and `observe` supplies
   a new read at each case checkpoint. Each observation includes `guildId`,
   `discordId` and `observedAt`. The checked room supplies `channelId`,
   `channelType` (`2` for guild voice) and the member's effective `canConnect`.
   The member's actual occupancy supplies `connectedChannelId` (`null` for
   a confirmed disconnect). For the refused return, the checked room is A
   and the member stays in B. Take these readings independently of the Web
   session and move response.
2. **Web Operations.** Attest that the serving staging build includes the
   [current-session receipt](https://github.com/TogetherWeOwn/two-web-next/pull/2794)
   and that its protected settings match the approved ordinary member and
   ordered pair. Confirm the configured Bot transport points to the approved
   staging receiver and record the settings to restore. Hand Bot Operations
   the independently verified serving Worker UUID and full commit from
   staging readiness metadata as `expectedRevision: { version_id, commit }`.
   Supply one scoped `webSession` pinned to staging, the exact Web origin and
   the fixture member.
   It supplies `request` and destination-only `move` using the same
   installed current session with fresh membership. Eligibility comes from
   `POST /__probe/voice-move/session` with `discord_id` and ordered `channel_ids`.
   The successful receipt is HTTP 200 with `matched: true`, `observed_at` and
   the exact pinned `revision` from the same authenticated session.
   A deployment record or a generic sign-in check alone leaves eligibility
   unconfirmed. The [session binder](../wrangler/scripts/staging-voice-session.mjs)
   submits the ordered fixture assertions and requires a bounded,
   private/no-store match receipt with the exact revision pin. It projects the
   pinned member and ordered pair into preflight with `observed_at` unchanged as
   `observedAt`. Ready, session and Discord preflight observations must be
   from the active window, at most 60 seconds old and never in the future.
   Preserve the producers' UTC timestamps with milliseconds.

   The dormant [Web handoff reader](../wrangler/scripts/staging-voice-web-handoff.mjs)
   binds a fresh authenticated companion match to the same scoped session's
   later private `404 not_found` companion refusal. Call `readStagingVoiceWebReady`
   with the approved fixture, session and revision. After Web Operations
   restores and independently verifies the disabled settings, call its
   `confirmDisabled` on the same installed session. Give each read a deadline.
   Both reads use the companion route, which does not submit a signed move.
   Keep the completion handle in process.
3. **Bot Operations.** The Bot staging custodian holds exclusive staging
   custody. That custodian confirms release of prior staging use from fresh
   protected status and hands the agreed nonoverlapping window to the operator
   responsible for running the fixture. The protected handoff
   records that operator's acknowledgement and the serving Bot SHA, deployment
   and owner epoch. Run under the existing `staging-lifecycle` lock.
   Treat a missing, stale or mismatched admission receipt, an overlapping
   staging use or an unconfirmed writer as incomplete admission.
   Use `verify_lease=true` in the
   [manual workflow](../.github/workflows/staging-voice-move.yml) from protected
   main on the first attempt for the exact serving Bot SHA. Take the unmodified
   ready and final status projections from its retained
   `staging-voice-move-lease-<run>-<attempt>` artifact as
   `previousReady` and `previousOff`. That rehearsal lease must be released
   or expired, OFF and stopped, with the final status within 15 minutes before
   a separate proof window acquires its own selected lease on the same SHA,
   deployment and owner epoch. The proof lease lasts at most 15 minutes.
   Leave time for cleanup inside the window.
   The existing voice lease selection uses `STAGING_USE_VOICE_MOVE=1` at
   [`staging-use-pipeline.mjs begin`](../wrangler/scripts/staging-use-pipeline.mjs),
   which must succeed before proof.
   [`runStagingVoiceMoveJob(env, proofInputs)`](../wrangler/scripts/staging-voice-move-job.mjs)
   requires `STAGING_VOICE_MOVE_PROOF=true` in the protected in-process
   invocation. It consumes the current run and attempt, the `expires_at`,
   `deployment_id` and `sha` outputs, and the final ready receipt, which
   supplies the epoch.
   Its protected inputs are `fixture`, `previousReady`, `previousOff`,
   `expectedRevision`, `webSession`, `observer` and the bounded staging-use
   `control` adapter for lease assertion, status and release. An approved
   in-process caller supplies those dependencies to
   [`bindStagingVoiceMoveProvider(dependencies)`](../wrangler/scripts/staging-voice-move-entry.mjs)
   and passes the returned provider to `runStagingVoiceMoveEntry(env, provider)`.
   The dormant `bindStagingVoiceMoveHandoffProvider(dependencies, { qualification, soakReceipt, webHandoff })`
   also requires the completed Web handoff and two protected Web records.
   Retain the [validated Web `staging-soak/1` receipt](https://github.com/TogetherWeOwn/two-web-next/blob/273d275b20bf686701e0a1b5f5ff25d46edb6fd5/docs/runbook.md#manual-staging-soak-receipt)
   unchanged as `soakReceipt`. Web Operations separately supplies
   `qualification` with `verdict: "qualified"` only after verifying the
   protected smoke, E2E and full soak. That decision carries the matching
   rollout fields and sample from the receipt. Both records must identify the
   independently pinned Web commit and Worker version.

   The completed Web handoff records the earlier disabled baseline. For a
   later proof, Web Operations must separately restore the approved enabled
   Web version and fixture settings before the runner's fresh preflight.
   Re-read the current serving version and refresh qualification if the
   allocation changed. A different Worker version needs its own approved
   qualification and handoff. Preserve the same installed session and ordered
   fixture. The eventual live run still needs its own cleanup readbacks.
   The entry uses the current job's lease, and the bound provider uses the
   job's clock. The in-process job returns `disabled`, `failed`,
   `passed` (mock evidence) or `passed_live`.
   The [live provider](../wrangler/scripts/staging-voice-move-live.mjs) binds
   the real transports from `staging` environment secrets and reads
   `previousReady` and `previousOff` from the rehearsal's lease artifact. Only
   it, over real transports and the pinned staging Worker, yields `passed_live`.
   Instead of the in-process disabled-baseline handoff, Web Operations'
   `qualification` for the pinned Worker version, the unmodified soak receipt
   and a fresh companion match on the same session admit the live run.

   Set `STAGING_VOICE_MOVE_FIXTURE`, `STAGING_VOICE_MOVE_WEB_SESSION` (the
   member's signed session cookie value), `STAGING_VOICE_MOVE_OBSERVER_TOKEN`
   (a bot other than the staging bot whose existing roles give it View Channel
   and Connect in both rooms, which Discord requires to read voice state),
   `STAGING_VOICE_MOVE_WEB_REVISION` (`{ version_id, commit }`),
   `STAGING_VOICE_MOVE_WEB_QUALIFICATION` and `STAGING_VOICE_MOVE_WEB_SOAK_RECEIPT`.
   Dispatch the [workflow](../.github/workflows/staging-voice-move.yml) from
   main at one commit: first `verify_lease=true` as the rehearsal, then
   `verify_lease=true`, `prove_move=true` and `previous_run_id` set to it. The
   proof refuses any other rehearsal run, and its lease must be acquired within
   15 minutes of the rehearsal's final status, so queue and approval time count.
   The job logs fixed checkpoint names, emits `staging_voice_move_member_leave_now`
   when the member must leave B and again on any failure, and prints
   `staging_voice_move_live_proof_passed` on success.

   For a protected live invocation, coordinate the ordinary-member custodian
   with the [proof runner](../wrangler/scripts/staging-voice-move-acceptance.mjs)
   before the cases. The runner confirms A to B (`moved`), then B to A
   (`not_permitted`, still in B), then a move to B while disconnected
   (`not_connected`). The ordinary-member custodian has the account leave B
   after the `after:not_permitted` observation completes. The `before:not_connected`
   checkpoint starts immediately. The observer must return a fresh readback
   after the departure within that same checkpoint call. Its budget is up to
   20 seconds, shortened by the remaining lease time.
4. **Stop and verify cleanup.** Stop the proof on any unconfirmed input,
   observation or move result, then proceed to cleanup. Never resubmit a move.
   Once `begin` emits `expires_at`, keep the enclosing unconditional
   `staging-use-pipeline.mjs finish` on that original expiry, including after
   proof admission failure. Confirm the protected final status is for the same
   run, attempt, expiry, SHA, deployment and epoch, with the lease released or
   expired, `voiceMoveEnabled: false` and `running: false`. After interruption,
   verify this status after native expiry. If cancellation leaves no
   `expires_at` output, Bot Operations checks protected `status` and native
   lifecycle evidence for that run and attempt. If the attempt acquired a
   lease, require the same-window OFF and stopped readback after native
   expiry. Record no lease only if the evidence confirms the attempt never
   acquired one and staging is OFF and stopped.

   Record the outcome and the minimum
   terminal readback from each owner against the same protected run reference,
   including when the proof stops early or is cancelled.

   | Owner | Terminal evidence |
   | --- | --- |
   | Ordinary-member custodian and independent Discord observer | The custodian confirms departure and the observer independently confirms `connectedChannelId: null`. |
   | Discord administrator | Changed overwrites are restored and effective permissions match the recorded baseline. |
   | Web Operations | Temporary settings are restored, the fixture is disabled and the session companion probe returns the private `404 not_found` refusal. |
   | Bot Operations and Bot staging custodian | Protected readback confirms lease settlement as above, `voiceMoveEnabled: false` and `running: false`. The Bot staging custodian acknowledges return of exclusive staging custody with no outstanding fixture writer. |

   Treat missing, conflicting or unconfirmed readback as incomplete cleanup
   and leave custody return pending. A mock verdict or a workflow conclusion
   alone leaves terminal state unconfirmed.

### Enable order and rollback

Every Worker secret change publishes a new Worker version, and the ownership
fence keeps a new version from serving until the Operator transfers ownership
(see [persisted ownership control](runbook.md#persisted-ownership-control)).
Stage the secrets with `wrangler versions secret put --env staging <KEY> --message <sha>` (a version
that is not yet deployed), deploy that one version, then run the takeover once.
Stamp with the live `/readyz` `build_revision` of staging; an unstamped secret-change version can
never form a rollback receipt (see `docs/production-deploy.md`). Precheck first:
`versions secret put` builds on the newest-created version, not necessarily the
serving one — confirm the last block of `wrangler versions list --env staging`
(the list prints oldest first, so the last block is the newest version)
is the serving version (same id as `wrangler deployments status --env staging`),
and if they differ redeploy the intended SHA through the workflow first (full rule
in `docs/production-deploy.md`).

1. Before staging any enablement secrets, verify that staging serves the
   intended build with the receiver still off. Confirm a successful deployment
   of the intended SHA and capture the live `200` `/readyz` response with a
   matching `build_revision` during the authorized deployment window, before
   staging use is released or expires. If the window closed before you captured
   readiness, wait for a separately authorized bounded staging-use window for
   that same deployment; do not probe idle staging. A merge alone does not
   prove deployment. `/health` and `/readyz` are unchanged.
2. Operator stages `TWO_INTERNAL_CALLERS` and `TWO_INTERNAL_CHANNEL_KEYS` (plain values), only under the separately authorized enablement contract. Keep the optional voice-move gate off during receiver setup.
3. Operator generates the key on the Operator host and stages `TWO_INTERNAL_KEYS`, and sets the website's `staging` environment secret `BOT_SHARED_SECRET` to the same value, without printing it.
4. Operator applies migrations `0423` (settings CAS) and `0424` (event outcome) first (the bot does not apply migrations; an enabled receiver's finish fails without the columns), then stages `TWO_INTERNAL_ACTIONS` as `1` **last**, deploys the version, and transfers ownership. The container restart applies the settings: an invalid combination exits the process (the receiver boots all-or-nothing) and keeps staging red until step 5.
5. Rollback: stage deletion of `TWO_INTERNAL_ACTIONS` (`wrangler versions secret delete --env staging TWO_INTERNAL_ACTIONS --message <sha>`, same precheck and stamp as above), deploy and transfer ownership; or use the existing Worker-version rollback. The route is absent again and the next container start carries no receiver setting.

Migration `0424` adds the nullable `internal_idempotency.outcome` column that
event receipts read back. Roll back in this order: disable the receiver (step 5)
and deploy the previous binary, then drop the column. Dropping it while this
binary runs fails every finish and every success replay, not only event receipts.

Migration `0448` adds nullable `stop_reason` columns to `internal_idempotency`
and `internal_action_log`, so a purge receipt and its terminal audit keep an
early stop's reason for outer replays. Every finish writes the column and every
replay reads it, so apply it before this binary and roll back in the same order
as `0424`: disable the receiver and deploy the previous binary, then drop both
columns.

TOG-16851 proved a loopback-only receiver never becomes healthy: the Containers
port check and `containerFetch` cannot reach it, so the container waited on 8091
forever. The fix binds the wildcard behind the Worker-set container marker (the
container network is presumed private — no private listener or network ACL was
verified; HMAC/caller checks are unchanged). If the startup
port check for 8091 fails after this change, roll back and hand the question to
the CTO.

## Authentication across a durable nonce commit

`AuthenticatedRequest::verify` authenticates the four v1 headers and exact body
bytes before evaluating the process-clock `ClockGuard` or checking freshness.
It neither parses JSON nor consumes a bucket. The returned capability is opaque,
non-cloneable and not printable. It keeps those same bytes, header values and
guarded process time across the async database wait.

`burn_durably(&InternalActionStore)` consumes that capability and grants a
`NonceBurnedRequest` only after a successful new nonce commit. The store checks
freshness again against its independent, persisted DB-clock high-water mark.
A replay, DB failure, incompatible skew or excessive DB rollback cannot grant
authorization. There is no volatile fallback. Do not restore a process-clock
guard from the DB-clock mark: they are different clock domains.

Only the burned capability exposes post-replay `authorize`: per-key bucket,
unique-key JSON parsing and action/feature checks, in that order. Cancellation
before commit never authorizes; cancellation after commit may burn an attempt
without executing it. The existing in-memory `authorize` uses the same stages
with its cache burn, preserving its ClockGuard and TTL-coverage checks.

This is still the legacy v1 signing contract. The [v2 specification](internal-action-signing-v2.md)
is not an implemented verifier. No unsigned caller/audience header is trusted.
Stable caller mapping, idempotency claim, action validation, outbound admission,
execution and durable finalization remain receiver responsibilities; this
capability does not itself permit a Discord effect.

## Automation import contract

`automations.import` accepts the version-1 command document produced by
`automations.export`; the existing MEE6 translation path is unchanged. Parsing
preserves command document order and duplicate names. Malformed wire entries
contribute to `skipped`; parsed definitions still undergo normal name,
description, template and trigger validation.

Planning simulates current content and case-insensitive trigger ownership in
document order. Each accepted occurrence sees the results of earlier accepted
occurrences, including those with the same name. Changed content requires
`overwrite: true`, even for a name first created earlier in this import;
identical content converges without overwrite. An accepted update releases its
previous trigger, including when it becomes slash-only. The next accepted
claimant owns a released trigger. Refused occurrences never change simulated
content or acquire/release triggers. Validation refusals are reported first,
followed by overwrite/trigger refusals in document order.

The transactional service applies only the exact parsed-entry indices accepted
by that plan, in document order, while holding the guild capacity lock. The
capacity precheck still counts the union of existing names and validated
candidate names and refuses the whole import before command writes if it is
over budget. Accepted same-content occurrences are rewritten and count as
`imported`; each rejected occurrence and malformed wire entry counts as
`skipped`. `conflicts` retains translation collisions followed by refused
overwrite/trigger names. Fresh rows are enabled; rewrites preserve the current
enabled flag and original creator/timestamp.

Each accepted occurrence has one audit ID
`<import-audit-id>#cmd:<name>#<ordinal>`, with a zero-based per-name ordinal among
all parsed occurrences, including rejected ones. The command writes, occurrence
audits and `<import-audit-id>#summary` commit together. The receiver replays the
committed summary's original counts and conflict names without replanning or
rewriting commands after later admin edits.

Authentication, durable nonce burn, action claims and feature gates are
unchanged. Overwrite still requires the separately configured
`TWO_INTERNAL_ALLOW_AUTOMATIONS_OVERWRITE` capability in addition to the base
automations flag. These import semantics do not enable ingress, publish
commands, grant capabilities or authorize a rollout. Parser/planner coverage
lives in `automation_import_occurrence_planner_acceptance`; the corresponding
`automation_import_occurrence_service_acceptance` suite checks transactional
rows, provenance, audit facts and replay readback on disposable databases only.

## Configuration contract

This is the direct-container parser contract, not the Worker secret allowlist.
For the shipped deployment use [Container wiring](#container-wiring); a parser
accepting an input does not mean the Worker forwards it.

`two_bot_core::internal_action_config::InternalActionConfig::from_env` returns
`None` when `TWO_INTERNAL_ACTIONS` is absent or exactly `0`. In that case it
never reads receiver keys or bind settings. Exactly `1` requests a receiver;
other values, including an empty or non-Unicode flag, are errors.

An enabled receiver requires all of these settings, without defaults:

| Setting | Meaning |
| --- | --- |
| `TWO_INTERNAL_BIND` | Literal IP plus explicit nonzero port. IPv6 uses brackets. No hostname, URL, public address or ephemeral port. A specific private IP always passes; the wildcard (`0.0.0.0`, `::`) passes only with `TWO_INTERNAL_CONTAINER` exactly `1`. |
| `TWO_INTERNAL_CONTAINER` | Required only with a wildcard bind: exactly `1`, Worker-set. Ignored for a specific private bind. |
| `TWO_INTERNAL_KEYS` | Existing comma-separated `key-id:secret` signing specification; each secret is at least 32 bytes. At most 64 keys, with unique IDs and distinct secrets. |
| `TWO_INTERNAL_CALLERS` | Comma-separated `key-id:caller` mappings. Exactly one entry for each signing key, no unknown entries. The caller is a stable logical identity, not a key-rotation version. |
| `TWO_INTERNAL_CHANNEL_KEYS` | Explicit nonempty comma-separated channel-key/Discord-ID map. Names are unique; IDs are canonical, nonzero, u64-representable snowflakes. |
| `TWO_INTERNAL_ROLE_KEYS` | Optional comma-separated role-key/Discord-ID map, empty by default. Names are unique; IDs are canonical, nonzero, u64-representable snowflakes. An empty map refuses every `role.assign` key; a malformed entry is a boot error. |

Key IDs, caller names, channel-key names and role-key names are 1–128 ASCII alphanumeric,
period, underscore or hyphen characters. Multiple rotating keys may identify the
same logical caller, but every key ID must have a distinct signing secret, even
for that same caller. The shared parser refuses secret aliases: the key ID
itself is not authenticated by the legacy signature format.

Runtime loads this separately from the gateway's health-only configuration
fallback. Invalid enabled configuration, missing gateway credentials/database,
a non-staging guild or private bind failure is fatal, not permission to continue
with a different bind or missing authentication. The authoritative runtime pool
backs the receiver; no volatile nonce or idempotency fallback exists. The private
listener binds before gateway/job task startup and shares their sticky shutdown
and bounded HTTP drain. Unexpected listener exit stops its sibling and jobs.
Binding privately does not approve ingress or replace TLS/network access controls.

Resolve `caller_for(key_id)` only after verifying the signature. Pass the stable
caller to `RequestIdentity::new`, together with the client's original idempotency
key and the exact authenticated bytes. Do not use the signing-key ID as that
identity: rotation must not grant a second execution of an existing intent.
Changing a caller mapping or target-channel configuration is an operational
identity/policy change, not an automatic migration of stored requests.

All configuration errors use fixed messages and setting names. Parser failures
are not forwarded because those errors can quote malformed input. Debug prints
only the bind address and counts, never keys, secrets or caller mappings.

## HTTP boundary and execution ownership

The following bounds belong to the Rust listener, independently of the Worker's
[sequential intake/forwarding budgets](#intake-forwarding-and-correlation).
Only exact `POST /internal/actions` is accepted; query strings and alternate
paths are refused. The boundary requires singleton v1 signing headers and
`application/json` (optionally `charset=utf-8`), rejects content encoding, and
caps header count/bytes (64/8192), body bytes (2 MiB), body collection (5 seconds),
active requests (32) and total request duration (20 seconds). These application
bounds are **not** transport connection/header-read limits; approved ingress
must supply those controls. No generic request tracing middleware is attached.
Rejections use bounded closed scalar telemetry with periodic/shutdown flushes,
never raw paths, bodies, signatures, secrets or unknown caller labels.

After authentication, durable nonce burn and per-key admission, the receiver
validates the announcement or the event mutation (`event_key`, and the full
event input plus staging-guild key resolution for upserts) and the original
`Idempotency-Key`, then atomically claims its intent and audit record. Only a
committed `Claimed` result permits an effect. Replay returns the stored
terminal response; mismatched payloads, in-flight or reconciliation-required
intents never send. The stable caller mapping preserves this ownership across
distinct-key rotation and restart. Upserts register their key only after
Discord confirms; cancels retain the mapping.

Runtime constructs the single-attempt announcement adapter with
`PgSendAdmission` over the same database/token authority as other governed
outbound paths, plus its local `CooldownGovernor`. Core inbound buckets and a
shared Twilight client are not substitutes for that durable gate. A Discord
429 installs the adapter's cooldown and stores a terminal refusal, never an
automatic resend. Unknown transport outcomes, cancellation or failed receipt
finalization retain durable ownership and require reconciliation. Success is
returned only after the receipt/audit transaction commits.

A local admission refusal (the guard, or a token lane held by another send)
proves nothing was sent, so the event claim is released and the same key may
retry, unless another intent has mapped the key in the meantime; that retry is
refused as a version conflict and needs a new key. Event reads and mutations share
one process-wide gate, so a mutation that has registered its key is visible to the
next read or mutation for that key. A request that cannot enter the gate within 8
seconds is refused `in_progress` before any claim. A claimed mutation runs to its
receipt in its own receiver-tracked task, even if the client has timed out, and
carries its admission permit with it: capacity stays held through receipt
persistence, so repeated timed-out clients cannot admit more than the 32-slot
work limit. A create whose Discord
call times out, gets a 5xx or an unreadable reply, or whose key mapping or mirror
write fails, can leave a Discord event with no key mapping; a create under a new
Idempotency-Key for that key would then make a second event. The same can happen
if the process stops mid-create. Callers must not re-submit a
`needs_reconciliation` operation under a new key: reconcile the Discord event by
hand first. An in-flight intent whose owner has stopped answers `in_progress` to its own key
until its claim goes stale, then `needs_reconciliation`; a live owner can still
finish after that. A panic after a claim answers `needs_reconciliation`. A 504 on a
mutation is an unknown outcome that may still complete: retry the same key only.
Shutdown latches drain mode — and a single shutdown deadline inside the shared
5-second HTTP drain budget — at the request: the Axum drain and the child join
share that deadline's remaining time, so an admitted handler holding a
connection cannot starve the child drain past the supervisor's backstop.
Shutdown stops new mutation effects after the claim (replay, in-flight and
reconciliation answers keep working) and releases the fresh provably-never-sent
claim so the same key may retry, then joins tracked children within the
deadline's remainder: clean completion is reported only after every child is
reaped, and work still in flight at the deadline is aborted and reported as a
drain timeout, never waited on past the budget. Aborted or failed children keep
their claim fence occupied, so a retry sees `in_progress`/`needs_reconciliation`
and never a second effect.
A claimed mutation holds the gate until it finishes, so a slow database can keep
queued requests waiting for their 8 seconds. The events poller writes the mirror
outside the gate, but both writers stamp `updated_at` with the same UTC-millis
clock and only overwrite rows at or below their own `observed_at`: a snapshot
taken before a mutation leaves that mutation's newer mirror row in place, and a
stale mutation write cannot overwrite a newer snapshot row; key mappings and
receipts are unaffected. Operators reconcile unknown event intents with the
inspection-first, explicitly confirmed `two-bot reconcile-event` CLI: list the
fenced intents, verify the Discord event by hand, then resolve the exact intent
as created/updated/cancelled (healing the key mapping for upserts) or no-effect.

The website-compatible envelopes contain `ok`, `request_id`, and either
`result.message_id` (announcements), `result.{outcome,event_id}` (event
upsert/cancel, with `outcome` replayed from the stored receipt, never
re-derived), `result.outcome` (membership: `assigned`/`already_held`,
`added`/`already_member`) or `error.{code,message,retryable}`. Durable replay
adds
`Idempotent-Replay: true`; inbound bucket refusal carries `Retry-After`.
Messages are fixed/redacted and all envelopes use `Cache-Control: no-store`.

## Relayed answer contract

The Worker relays only envelopes the receiver's constructors emit
(`crates/core/src/internal_actions.rs`, `crates/bot/src/internal_action_http.rs`).
Every relayed body carries the forwarded `request_id` (generated shape, echoed
by the receiver); a missing, misshapen or mismatched id fails closed. Extra
fields and the receiver's message text never leave: callers see the shapes
below and nothing else.

These are receiver wire shapes, not a claim that every family is enabled through
the shipped Worker. [Container wiring](#container-wiring) determines which gates
and role targets can reach it.

Success (`200` only, `result` always an object, no `error` key):

| Family | `result` | Notes |
| --- | --- | --- |
| announcement.post | `{message_id}` | |
| event.upsert/cancel | `{outcome, event_id}` | `outcome` replayed from the stored receipt |
| event.read | full observed event | behind its allowlist flag |
| voice.snapshot | live voice-room listing | behind its allowlist flag; refuses `discord_unavailable` unless the gateway is connected, so a warm cache never serves stale occupancy mid-reconnect. A rebuilding, unavailable or busy cache also refuses instead of serving a partial listing. Each room carries `occupied_since` (Zulu instant the current continuous occupancy began, or `null` when unknown — empty rooms and joins the gateway never witnessed are unknown, never guessed) and, only on the room bound to a currently-windowed event's voice channel, `event_key` (absent means unlinked). A store error behind the key map refuses `internal` instead of serving key-omitted rooms |
| settings.get/set | `{key, ...}` plus top-level integer `version` | `version` beside `result`, never inside |
| voice.move_member | `{outcome, from_channel_id}` for `moved`, `{outcome}` for `already_in_room`, `not_connected`, `not_permitted`, `room_full`, `room_gone` or `bot_not_permitted` | Keyless and limited to the staging guild. Domain refusals have zero affected members. |
| automations.export/import | command document / `{imported, skipped, conflicts}` | |
| role.assign / guild.add_member | `{outcome}` | `assigned`/`already_held`, `added`/`already_member` |
| supporter_role.sync | `{outcome}` | `changed`/`unchanged` |
| moderation.\* | `{outcome[, affected]}` | |

The website signer derives `discord_id` from the authenticated session and signs it with `channel_id`.
The bot uses that subject for rate limits, permissions, the PATCH and terminal audit.
The member bucket allows a burst of six and refills one token every 50 seconds.

A move requires fresh gateway occupancy and destination permissions. The receiver decides
`not_permitted` and `not_connected` before sending a PATCH and sends at most one PATCH.
Finite cooldowns return HTTP 429 `rate_limited` with a validated `Retry-After`. An indefinite
PATCH cooldown keeps the durable send fence and returns HTTP 502 `discord_unavailable`.
A lost reply leaves the move unconfirmed. A bounded retry uses a new nonce and can return
`already_in_room` after newer gateway evidence clears the member hold, or `discord_unavailable`
if the hold persists. An arrival before PATCH settlement can count as both occupant and reserved
seat, so a move can return `room_full` until a newer transition reconciles that member's hold.

Snapshot event links use accepted, non-member `event_instance_windows`
evidence (migration 0472), not channel-claim dates or the continued existence
of a mirror row. Poll swaps and confirmed action responses synchronize it in
the mirror transaction. Rescheduling updates the window, never the immutable
instance identity. A completed event with a confirmed end retains only its
original end + 15 minutes after ordinary mirror omission; omission of a live
or unknown event does not manufacture completion. The committed guild snapshot
epoch fences stale/equal liveness replays, even for a never-mirrored legacy
binding. Ordinary omission records a separate `omitted_at` fence for ordering
and rollback recency without advancing the last confirmed lifecycle stamp:
a delayed terminal observation newer than that stamp still applies to an
established instance. Confirmed completion with a finite end proves grace;
cancellation or confirmed deletion revokes it, even if a compatibility-only
mirror replay has a newer stamp. Ambiguous instances or multiple site aliases omit
`event_key`; database failure still refuses the snapshot. Legacy bindings
alone never backfill live evidence. This does not add end times to `event.read`,
change v1, persist occupancy or require a new privileged gateway intent.
Confirmed deletion has a transactional store seam; no gateway deletion consumer
or additional gateway intent is added here. An ordinary missing poll row is
never treated as a confirmed deletion.
The production snapshot flag remains off pending separate rollout acceptance.

Refusals keep their code, status and retry policy with the fixed message
`request refused`:

| Code | Status | Retryable |
| --- | --- | --- |
| malformed | 400 | no |
| unauthorized | 401 | no |
| stale_request | 401 | no |
| action_not_allowed | 403 | no |
| not_found | 404 | no |
| method_not_allowed | 405 | no |
| request_timeout | 408 | yes |
| replayed | 409 | no |
| version_conflict | 409 | no |
| in_progress | 409 | yes |
| needs_reconciliation | 409 | no |
| discord_rejected | 422 | no |
| rate_limited | 429 | yes |
| internal | 500 | yes |
| discord_unavailable | 502 | yes |
| no_effect | 502 | no |
| busy | 503 | yes |
| upstream_timeout | 504 | yes |

Compact next-action map (the `retryable` flag is the machine rule; the map is
the human gloss):

| Situation | Next action |
| --- | --- |
| `retryable: true` (408, 409 `in_progress`, 429, 500, 502 `discord_unavailable`, 503 `busy`, 504) | For keyed actions retry the same `Idempotency-Key`. For keyless self-moves use fresh signing headers. Honor `Retry-After` when present. |
| `needs_reconciliation` (409) | Reconcile by hand first (see the event rules above); never re-submit under a new key. |
| `replayed` / `version_conflict` (409) | Same key already decided or superseded: read the stored outcome, use a new key only for a new intent. |
| 401 / 403 | Fix the caller: signing key, timestamp/nonce freshness, action allowlist. Do not retry the bytes. |
| `malformed` (400), `not_found` (404), `method_not_allowed` (405), `discord_rejected` (422), `no_effect` (502) | Fix the request: shape, route, verb, payload or target state. |
| `unavailable` (503, Worker-only) | Inspect container readiness, ownership and correlated logs; transport failure, oversize, deadline-aborted response collection or an unusable receiver answer is not a receiver verdict or proof of no effect. Retry the same intent key only, with fresh signing headers. A dark route is absent (404), not this envelope. |

## Tests

`wrangler/test/receiver-docs.test.ts` checks this source of truth offline against
`BODY_TIMEOUT_MS`/`REQUEST_TIMEOUT_MS`, synthetic `handleActionsIngress` outputs,
validated/minted headers, actual refusal log fields and the real DO's startup
environment with excluded inputs present. Negative fixtures restore the stale
deadline, header, log and role-key claims and must fail conformance. The
`WORKER_DOCS` selector registers this input; `npm test` discovers the check.
From `wrangler/`:

```sh
node --import ./test/cloudflare-loader.mjs --test test/receiver-docs.test.ts test/internal-actions.test.ts test/container-env.test.ts test/span-correlation.test.ts
npm run typecheck
npm test
```

These commands use synthetic fixtures only. Do not execute enablement or
rollback examples as documentation validation; this correction authorizes no
secret staging, ingress change, deployment or capability widening.

The configuration unit tests use only the existing public signing vectors. They
exercise dark defaults, strict enable values, missing/non-Unicode settings,
private literal binds, wildcard binds only with the container marker,
distinct-key rotation with caller continuity,
duplicate/ambiguous mappings, same-secret aliases for the same or different
callers, canonical channels and redaction.
They do not read runtime credentials, open sockets, access databases or send to
Discord.

Receiver tests use a module-private injected effect and guarded, migrated
`TestDatabase` instances. They cover protocol caps and body deadlines, request
capacity, redacted authentication failures, nonce-before-parse ordering,
concurrent/restarted/key-rotated replay, byte mismatch, unsupported actions,
membership happy-path/replay/refusal (allowlisted role assignment, OAuth-backed
joins, redacted unknown-key/malformed refusals, dark add-member flag),
cancellation/stale ownership, unknown/no-effect outcomes, unavailable stores,
failed receipt finalization, event verb flags, malformed event bodies (including a
101-character location), concurrent creates for one key, a gate-wait refusal before
any claim for a mutation and for a read, a mutation completing its receipt after its
client is dropped, a mirror failure reported by the mutation path, admission-refusal
release for creates and cancels, and listener supervision. Nonces are generated
fresh for each attempt; the nonce-replay test intentionally reuses one generated
value. They do not send live Discord actions.

Combined receiver/real-adapter acceptance uses an ephemeral loopback HTTP double
and independent migrated test pools. It covers successful durable receipts,
rotation/restart replay, single-attempt 429 refusal, token-wide holds blocking
new intents and other transports, and invalid receipts retaining both intent and
send-lane ownership. The Discord crate's `test-support` origin seam is enabled
only as a bot dev-dependency: it refuses non-loopback origins and executors without
admission. Runtime construction has no origin override. Added test source is not
evidence of execution; record exact-head compiler/test results separately.

On the persistent controller, run compiling checks only through the approved
bounded-cache wrapper, for example:

```sh
python3 scripts/cargo_cache.py run -- test -p two-bot-core --lib internal_action_config
```

If cache admission is refused, retain that result and use the existing hosted CI
path; do not substitute a target directory or invoke Cargo compilation directly.
