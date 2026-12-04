# Channel moderation runtime integration

`/purge`, `/slowmode`, `/lockdown` and `/unlock` share the channel moderation
runtime with the private `/purge-preview` and `/channel-inspect` reads. `TWO_MODERATION` remains default-off. This change does not activate
a live guild; verification uses synthetic interactions, loopback REST/gateway
doubles, and isolated test-service schemas, never production/staging credentials.

## Shared composition and dispatch

`bot::CommandRuntime` is the single startup composition owner. The channel
runtime uses the same `core::InteractionRouter`, cloned shared
`discord::ActionExecutor`, and SQLx pool as sticky/feed commands. Registration
uses `HandlerId::Moderation`; no second router, registry or HTTP client exists.

The shared router adjudicates the configured guild, feature gate and runtime
permissions. The invoking channel is authoritative. The channel domain validates
required reasons, purge 1–100 and slowmode 0–21600. Lockdown changes only the
@everyone lockdown bits: SendMessages, SendMessagesInThreads, CreatePublicThreads,
CreatePrivateThreads and AddReactions. A role- or member-specific overwrite that
allows sending still wins; lockdown does not edit it. Unlock requires the
recorded recovery seed and restores exact original masks or deletes an
originally absent overwrite.

Purge lists the newest `count` messages, then bulk-deletes those under 14 days
old and deletes older ones one by one, because Discord rejects the whole bulk
call when any message is older. It never deletes pinned messages or this bot's
own posts (ticket, sticky and LFG panels), so it can delete fewer than `count`;
the reply reports the number actually deleted. A message that vanished after
the listing is skipped. If a later delete is refused or rate limited after some
messages are gone, the purge stops and reports the count so far. An ambiguous
failure (5xx, timeout) keeps the claim and lane for reconciliation.

READY publishes the router's complete gated registry, including the other
builtin slices. RESUMED-only startup resolves the application through the same
executor and synchronizes once per process. Failed publication remains retryable
on a later connection event. The current registry has no custom-command store;
when that slice lands, its reader must join the shared full-set publication.

Gateway dispatch admits tasks synchronously into six independently bounded
lanes: 16 message workers, 16 interaction workers, one registry worker, eight
reserved interaction workers, eight busy-reply workers and eight self-role
reaction workers. It never waits for
command SQL/REST or creates queued/spawned waiters. At saturation, events are not
admitted and cannot cause effects.

Interaction admission has three rules (`interaction_admission.rs`). One member
holds at most three admitted interactions. A built-in slash command whose
permission row requires guild permissions, invoked by a member whose resolved
permission bits satisfy that row, tries the reserved lane first and may spill into
the shared one; open commands, custom commands and component selects never enter
the reserved lane, so a burst of them cannot starve moderation. A refused member
or a full lane gets one ephemeral "busy, try again" callback on the busy-reply
lane; if that lane is full too the event is dropped with a log line only.
Overlapping READY/RESUMED syncs coalesce while publication is in progress. A scope guard aborts admitted work
when the shard exits or its supervisor cancels it. Interrupted channel work
retains durable uncertainty; cancellation never releases an ambiguous effect.

## Private inspection before acting

`/mod-preflight` privately shows whether the bot has View Channel, Read
Message History, Manage Messages, and Manage Channels in the text or
announcement channel where it runs. It takes no options. The command is
available to the paired bot in Together We Own and its staging guild. On
every call, Discord REST must confirm that the caller still has Moderate
Members. The command checks channel access using live roles and overwrites.

When Discord returns Missing Access, the command reports all four permissions
as denied only if Discord's permissions for that invocation show that the
caller could use the channel and the bot could not view it. Incomplete or
conflicting evidence gets a private retry message. The report performs no
moderation writes or database reads.

`/purge-preview count:1..100` uses the same Manage Messages gate, history page,
canonical message IDs and pin/own-bot filtering as `/purge`. It lists up to
`count` newest messages once; it does not refill past exclusions. The private
reply reports listed/targetable counts, first/last candidate IDs and localized
creation times, pinned and own-bot exclusion counts (which can overlap), and
system-message count. System messages are not excluded by the existing purge
planner; Discord can still refuse their deletion. Age is a bulk exclusion, not
a complete deletion exclusion: the shared planner sends older messages singly,
uses a one-hour margin below 14 days, and never bulk-deletes a lone candidate.
The preview says **not a guarantee**: history, pins, permissions and age can
change between sampling and execution. It never echoes message content.

`/channel-inspect` takes no options and requires Manage Channels. It reports
saved lockdown presence via `get_lockdown`, not proof of the live overwrite.
A missing recovery record is `none`, not a store error. A saved reason is capped
at 512 characters and shown verbatim only in the staff-private response, with
all mentions disabled. The stored RFC3339 timestamp supplies its calendar date;
only a successful lockdown audit matching guild, channel, reason and saved time
supplies the setter. Unknown or mismatched metadata is explicitly `unknown`.
Live slowmode comes from a validated same-guild text/announcement channel GET;
missing/zero delay is `off`. A failed live read preserves the saved half and
shows `unknown` with retry guidance. Slowmode setter/time are unknown because
those facts are not durably stored. Store failures and channel-identity
mismatches refuse privately without exposing stored facts.

Both reads use the shared ephemeral defer/original-response edit lifecycle.
They take no audit reason and branch **before** audit, idempotency, claim or
channel-lane admission, including refusals. They perform only SELECT/Discord
GET operations apart from the private response itself. No channel/message,
configuration, audit, claim or lease write occurs. Read requests do not increment
moderation-enforcement metrics. They leave the mutating commands unchanged and
authorize no registry publication or production activation on their own.

## Interaction lifecycle and durable exclusion

`ChannelModerationRuntime::respond` owns the channel interaction lifecycle:
ephemeral defer before SQL/REST with a two-second acknowledgement deadline, then
an original-response edit through the shared executor. Failed or ambiguous defer
admits no mutation. Replies suppress mentions and bound content. Edit failure
never repeats an accepted effect; logs/errors exclude interaction tokens.

Migration 0123 (main's `moderation_channel_executions`, shared with the website executor) holds the single fence. `claim_channel` reserves one
channel lane only for a current in-flight ticket, excluding different request
keys as well as duplicate retries. There is deliberately no expiry: ambiguous
HTTP outcomes or process loss require reconciliation, not another mutation.
The runtime DML role explicitly includes this table; the web-reader role does not.

For a genuinely wedged lane, the local operator-only
[`moderation release-channel` CLI](channel-lane-reconciliation.md) prints the
matching rows before explicit confirmation, compares the inspected generation,
audits the previous state and operator, and preserves the lockdown recovery seed.
It retires the old key as `done/operator_released` rather than allowing redelivery
to repeat an uncertain effect. Operators must quiesce original workers, establish
old REST settlement, and read actual Discord overwrites and slowmode first; the
CLI cannot cancel a delayed unlock or prove it safe.

`finish` atomically performs generation-fenced completion, audit insertion,
confirmed unlock recovery cleanup and lane release. False means no finalization
occurred and must never trigger another effect. SQL failure retains the claim,
lane and recovery seed; retry only persistence with the same ticket/result.
The older `complete` method alone does not release a runtime lane.

A failure releases the lane (via `finish` with a `refused` reply) only when it
proves no mutation was accepted: a local guard or build refusal, a confirmed
400/401/403/404/405 rejection, a 429 (Discord documents it as not processed),
or any failure of `/purge`'s history read. `/purge` runs the read and the delete
as separate phases, so a 5xx, timeout or unreadable body on the read cannot
strand the lane; the website executor already splits them the same way. A failed
delete, overwrite write or slowmode PATCH with an ambiguous result (5xx, timeout,
unexpected status) still keeps the claim and lane.

The first lockdown seed is persisted before PUT and repeated locks preserve it.
A proven rejected first lock can retire its new seed because the original state
was not changed; a rejected repeated lock keeps the original recovery seed.
Unlock without tracked recovery refuses instead of clearing a manual deny.

## Shared member ledger contract

The examined main does not contain the member runtime slice. Its branch uses
`timestamptz` for shared claim/audit timestamps. Additive migration 0124 converts
these three shared columns without changing applied 0120; channel SQL binds ISO
strings with `::text::timestamptz`. Lockdown timestamps remain TEXT. Legacy
row/result/generation preservation and both insert shapes have regressions.
This is a shared-schema contract, not proof of both actual runtime stores:
integrated compatibility must be checked when the member slice merges.

## Verification and remaining gate

PR CI is the Rust verification of record under the 2026-10-01 CEO decision on
TOG-11174; this public repository now selects standard GitHub-hosted `ubuntu-latest`.
The deferred Operator cache rollout TOG-10906 does not gate PR CI. Controller
compilation still requires admitted bounded-wrapper leases; no direct/unadmitted
controller compilation or workflow dispatch is used. Local noncompiling checks
cover formatting, migration locks, Docker dependency fixtures, guarded channel
CI routing/job-isolation fixtures and the secret Debug guard.

Both required checks and nightly DB sweeps run in job containers with service-name
Postgres endpoints and no published host port. Fixed-loopback fixtures use a
job-private forward, never a host-network alias. Nightly routes all channel
store/runtime acceptance separately onto their guarded `agent_test` database;
no test is dropped or run against the broad sweep's incompatible bootstrap URL.

CI runs channel runtime/store acceptance and the shared command-runtime DB suite.
New integration regressions exercise complete-registry sticky/feed coexistence,
disabled-channel defer/audit/refusal, bounded admission/scope cancellation, and
a real Twilight shard that keeps checkpoints/heartbeats moving during a slow
channel mutation and retains the in-flight lane after cancellation.

Historical lifecycle checkpoint `25a032b5d91f3139e913bdb908100c79e7d0f30d` passed
15 runtime acceptance tests, 19 executor regressions and Discord DB-feature
Clippy before integration of newer main. Those results do not certify the new
composition/dispatch head. Exact-head PR CI and independent Code Reviewer
approval/squash merge remain required; no review, merge or deployment is claimed.
