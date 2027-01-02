# Durable Discord send admission

This is an outbound token-wide gate, not a scheduler, inbound caller throttle,
execution claim, or idempotency store. It deliberately trades availability for
fail-closed behavior. No credentials, receiver listeners, or deployments are
installed by this change.

## Callable interface and authority

`two_bot_core::send_admission` exports `SendAdmission`, `AdmissionPermit`,
`LaneOutcome`, `LaneFinished`, `run_in_lane`, `AdmissionError`, `SendCooldown`,
`TokenKey` and, with feature `db`, `PgSendAdmission`.

1. Apply migration `0361_discord_send_admission.sql` through the existing,
   separately authorized migration process. Every consumer of the same token
   must use the **same database authority**. Container gateway/sticky/jobs use
   `Config.database_url` (`DATABASE_URL`); administrative tools use
   `TWO_DATABASE_URL`, which must reach that same database for the same token.
   A distinct administrative data-import target is not an admission authority.
   The print-only role plan/verifier grants `two_bot_runtime` SELECT, INSERT
   and UPDATE on this lane only; DELETE/TRUNCATE and reader/PUBLIC access are
   forbidden. Apply that reviewed plan separately, not through runtime startup.
   The table is explicitly `public.discord_send_admission`: changing
   `search_path`, guild, channel, caller or process cannot split its lane.
2. Construct `PgSendAdmission::new(pool.clone(), bot_token)` and share it through
   `Arc<dyn SendAdmission>`. Identity is SHA-256 of the domain separator
   `two-bot-next/discord-bot-token/v1\0` plus the canonical credential (one
   optional `Bot ` prefix removed). Callers cannot choose a namespace. The
   credential is high-entropy; its fingerprint is not a reversible secret.
   Neither raw credentials nor provider text/content are persisted. Debug
   output redacts the identity and authenticated transports' credentials.
   Caller-supplied Authorization headers are rejected before admission or I/O;
   the sensitive wire credential can only be the constructor-bound token.
3. `admit().await` atomically commits an occupied generation before any HTTP.
   Busy, finite-held, or indefinite-held lanes return `AdmissionError::Blocked`;
   unavailable/missing storage returns `Storage`. This interface does not wait
   or poll for another sender. Callers report/defer new independent work.
4. `AdmissionPermit` is `#[must_use]` and finishes via
   `permit.finish(outcome).await -> Result<LaneFinished, AdmissionError>`,
   where `outcome` is `LaneOutcome::Sent`, `LaneOutcome::Refused(cooldown)` or
   `LaneOutcome::Unknown`. `Sent` and `Refused` atomically extend the hold and
   release occupancy conditional on the exact generation; `Unknown` keeps the
   lane occupied until the lease expires or reconciliation runs.
   External `PgSendAdmission::extend` is monotonic and cannot release a claim.
   Finishing never clears an existing indefinite or longer finite hold.
   **A complete HTTP exchange is not a certain mutation.** `HyperTransport`
   splits reads (`send_get`) from writes (`send_mutation`), where callers
   return a `LaneVerdict<T>` (`Sent`, `Refused`, or `Unknown`) and the
   transport settles the permit before returning `SettledExchange<T>`.
   `RawResponse` never carries an unsettled permit. Transport defense in depth
   restricts `Sent` to 2xx and `Refused` to 429 or `is_definitive_rejection`
   (400/401/403/404/405/413/415/422); 5xx, redirects, request timeouts,
   truncated bodies, and missing receipts stay `Unknown`. Message creation
   never substitutes an empty id for an unreadable receipt, and guild-config
   restore validates its resource-id receipt before release. Reads have an
   explicit separate policy: a fully collected read-only failure may release
   admission and be retried.
   Waiting for a busy lane, its time limits, its poll cadence, the start-cutoff
   fence, and the pre-wire-only `AdmissionError::Blocked` retry rule live in
   `two_bot_discord::LanePolicy`. Every interactive or ticket verb requires a
   `LanePolicy` argument so callers pick a policy instead of skipping wait
   logic. Interaction callbacks and `ReceiptUntil` enforce the deadline as a
   start cutoff (`StartBy`): an attempt admitted at or after cutoff releases
   its permit unused without sending, while an attempt admitted in time keeps
   its full wire timeout so it is not cut off mid-flight with the lane held.
   `ActionExecutor::before_release` runs its fence step after Discord's 2xx
   receipt and before the transport finishes the lane.
   The calls of a search for a lost message are an exception. They read a channel's
   history and the bot's own id, and `ActionExecutor::close_lost_message` turns off the
   button of an ended giveaway whose message id was never saved. No member waits for
   them, and Discord may never answer them. A click has 2.5 seconds for admission and
   its own answer, so a click cannot wait for such a call, however short its limit is.
   `ActionExecutor::send_for_search` asks the lane with `check_until` and does not take it.
   The check is one statement that only reads. It admits a call exactly when a claim would,
   so these calls are refused while another call has the lane, a strict claim is not
   settled or a hold is in force, and they are paced and counted. The search for a lost LFG
   message waits for its turn after a lookup, and it ends that turn before it sends. While
   they wait for an answer, for two seconds at most, any other call can go out next to them.
   A process that dies at any moment of such a call leaves the lane as it was.

   A 429 still installs its hold, also while another call has the lane. No occupancy stands
   in for the hold until the database has it. So the process refuses its own calls from
   the headers of the 429 on, with every gate for the same token and database. It saves the
   hold at once, and again until the database accepts it or the limit ends. Other processes
   see the limit only once it is saved. If the database refuses the hold and still admits
   calls, another process can send until then. If the process also dies before the hold is
   saved, nobody knows of the limit until Discord refuses the next call. So searches do
   not cause a limit by reading a channel again right after another one, in any process.
   `claim_history` keeps the time of the last search in the database.
   The fence keeps an uncertain effect from being repeated, and the edit has none to
   repeat: nothing else edits that message, and the same edit twice leaves the same
   message. The job also reads the message again before another try, and does not edit
   it if the button is off. Do not use this for another mutation.

Finite deadlines use the database clock. All Discord channel/bucket cooldowns
are conservatively promoted to the whole token. Both header and body timing are
considered; the longer valid delay wins. Missing/unrepresentable timing installs
an indefinite hold, not the legacy guessed/capped sleep. A legacy local sleep
may still be shorter: the next attempt must acquire the gate again and is refused
until the durable hold allows it.

## Transport/bootstrap handoff

- **Announcement receiver:** use
  `AnnouncementExecutor::with_admission(twilight, channel_keys, admission)`.
  It rejects a gate for another credential. The old `new` cannot send to live
  Discord without admission; it remains usable for private loopback fixtures.
  The receiver owns authorization, durable effect claims, receipt/audit
  persistence and HTTP responses. It must persist `RateLimited` as **terminal
  definitive no-effect**, even if admission completion reports a storage fault,
  and never resend that idempotency key. A later independent intent can be
  refused as `NoEffect(Refusal::SendAdmissionBlocked)` before wire I/O.
  `Unknown` retains both the receiver's effect claim and the gate's occupancy.
  The transport still has one attempt, no redirects/status/connection retries,
  one ten-second deadline, and a 64-KiB response cap.
- **ActionExecutor/command runtime:** use
  `ActionExecutor::with_admission(token, optional_proxy, admission)`.
  `CommandRuntime::from_env` constructs this gate using its existing runtime
  pool. Every actual request, including callbacks, sticky/feed command
  publication, sticky posts/deletes and every retry, uses the raw governed transport. Its
  bounded response cap is 8 MiB for list/history responses. Local legacy pacing
  is additional, never the authority. Ungoverned constructor paths accept only
  explicit loopback HTTP fixtures; real Discord is refused.
  One exception to the immediate refusal: before a retention run the bot asks which
  servers it is in, and Discord may take up to five seconds per answer. If such a lookup
  keeps another `ActionExecutor` call of the same process from the lane, that call waits
  for its turn and retries once the lookup ends. If a reply attempt from this process is
  still active when the lookup ends, a waiting call waits for active reply attempts to
  finish and retries pre-wire refusals while they clear within its wait. The refused
  attempt never reached Discord. The
  wait ends after ten seconds, or for a read with a deadline at that deadline. The reads
  of a start have the [boot window](#boot-window) for it. Calls that waited go one after
  another, before the next lookup. Each starts once the one before it has given the lane
  back. A self-role call takes its turn first, before the last check that the change is
  still wanted.
  Replies to interactions do not wait for the lookup. They
  [take the lane from it](#replies-and-reads). If the lane still refuses the reply during
  the lookup — for instance because of another reply — it tries again every 20 ms: a
  callback or a component edit other than the RSVP answer for up to 2.5 seconds, and the
  RSVP answer or any other edit, follow-up or original-reply delete for up to ten. Once
  the lookup ends, a reply that is still refused gives its turn back right away, so later
  calls do not wait behind it. Any other holder of the lane still refuses a call at once. A ticket opening then tries
  the call again for up to six seconds. An attempt that gets the lane after that gives it
  back unused. Interaction callbacks, interaction edits and answers to text commands such
  as `!faq` try again for up to 2.5 seconds. The answer to an acknowledged onboarding
  choice, a welcome and a goodbye try again for up to 62 seconds, just above the 60 s
  lease. If the lane stays busy, a text command writes a `failed` audit row with the
  reason `not_sent`. A callback that gets the lane in that time keeps its full five
  seconds for the answer: one cut off on the wire would hold the lane until its lease
  ends. A lobby card's role change tries again for up to five seconds, and reads the role
  policy again before each attempt. A sticky repost tries again for up to 2.5 seconds too,
  for its post and for the delete of the copy it replaces. If the lane stays busy during
  the post, or Discord answers the post with 429, the sticky stays where it is and tries
  again five seconds later, also when nobody writes in the channel. The lane refuses these
  tries until the delay that Discord asked for is over. If the delete fails, the bot tries
  it again later without further chat ([runbook](runbook.md#old-sticky-messages)).

  The scheduler gets one reminder attempt per event start. Before it uses that attempt,
  it takes the lane and gives it back unused. If the lane is busy, the scheduler checks
  again on the next run, 15 seconds later. That could be too late for an event that starts
  within 20 seconds, so for such an event the scheduler waits for a lookup or cooldown to
  finish and checks the lane until the event starts. It never claims the reminder while it
  waits. If the lane stays busy until then, the next event still gets its own check. Once
  the reminder has the lane, it gives it back unused if the event has started or Discord's
  newest event list no longer has it at that time. A read of that list gives its answer to
  the reminder before it gives the lane back. A reply can [take the lane from such a
  read](#replies-and-reads). The reminder then waits until that read has its answer or has
  failed, six seconds at most. It does not keep the lane during that time.
  Another request can still take the lane between that check and the reminder post. The
  lane then refuses the post before it reaches Discord, so the scheduler gives the attempt
  back and a later run tries again as long as the event has not started.

  A press on a lobby control tries for the lane until the press is 2.3 seconds old, or 2
  seconds if at least eight others already hold lobby places. If the lane is still busy or
  that time has already passed, Discord has received nothing, and the control does not run.
  The bot then attempts at most one busy reply through the voice client, which does not use
  the lane. It makes that attempt only if a busy place is available before the press is 2.5
  seconds old, and records `lobby_late`. Otherwise it sends nothing and records
  `lobby_unsent`. An attempt does not guarantee delivery, and the bot never retries it.
  Any other failure of the callback is recorded as `lobby_delivery`. The control does not
  run, and the bot neither tries again nor sends a busy reply. For example, if the
  admission storage fails, the callback is not sent. If a callback gets the lane and its
  outcome is unknown, Discord may already have it.

  Answers to text commands go one at a time and leave the lane free for 25 ms in between,
  so a slash command or a sticky does not have to wait for a whole burst of them. An
  answer that is still in line after 5 seconds is not sent and gets the same audit row.

  When a member chooses games or a session, each read and each role change tries again for
  up to ten seconds. The choices of one member run one after another, in the order in which
  the bot received them. The 90 seconds that a choice may take begin when the earlier one
  has ended. A session change or a shutdown also ends a choice that still waits.

  The attempt row of a text command says how far it got:

  - `queued`: the bot did not try to send an answer. The bot never picks up such a row by
    itself. A restart usually resumes after the saved gateway position, so Discord does not
    repeat most of these messages and they stay `queued`. If Discord does repeat one, the
    command may wait for its turn again. The repeat counts for the member's cooldown from
    that moment, in every process. It can be refused by the cooldown or end as `not_sent`.
  - `delivery_pending`: the command left the line. This is set once, before every outcome,
    also for an answer that is refused or waited too long. The result row has the outcome.
    Without a result row the outcome is unknown. The bot never tries such a command again.
    A repeat of it leaves no new cooldown.

  The bot looks up one `!word` message of a member at a time. The others wait and count from
  the moment they arrived:

  - The order is the one in which their tasks reach the lookup. That is usually, but not
    always, the order in which Discord sent them.
  - If a stored cooldown refuses a lookup, it also refuses the messages that waited for it.
    The message that holds this cooldown and messages that arrived after its end get a
    lookup of their own.
  - At most 8 messages of one member and 32 in total wait, each for at most 5 seconds. More
    are refused without a record, like any message inside a cooldown. A `queued` command
    that Discord repeats can be among them and then stays `queued`. With a healthy database
    that happens when Discord repeats it together with many other `!word` messages. It
    also happens when an earlier lookup of the member keeps it waiting for 5 seconds.
  - A message can move the channel's sticky only after its wait. A refused message still
    keeps its slot until it has read that sticky. Each
    member whose lookup is stuck also holds one of the bot's 5 database connections. If a
    few stuck members send hundreds of messages a second, or if 5 are stuck, the 64 slots
    can run out. Further `!word` messages are then dropped and counted in
    `two_bot_dispatch_drops_total{lane="messages"}`.
  - A `!word` that is no command takes the member's cooldown in the memory of the bot too.
    If Discord repeats one after a restart, it can refuse a `queued` command of the same
    member that is repeated within 5 seconds.

  Some calls never wait for a lookup:

  - A staff audit post, because it goes out right after its permission. A refusal by the
    lane proves that nothing was sent, so the post stays queued. The next sweep asks for
    permission again and sends it with the same nonce. Only a post that may have reached
    Discord is looked up instead of sent again.
  - A paced kick and the registry publish at boot, which repeat on their own.
  - Member actions and voice moves from the website, which fail at once.
- **Website-contract jobs (added to main during this change):** the supervised
  counter/rank/events adapters construct a governed ActionExecutor from the same
  gateway `DATABASE_URL`. Community presence probes reuse that same executor for
  guild/member reads. Their lazy admission pool preserves startup/parking
  behavior; every authenticated roster/role/event/presence read fails closed before
  wire I/O when the shared lane is held or unavailable.
- **Cutover:** the three Discord-reading CLI bootstraps call
  `RestClient::from_env`. It requires the runtime `TWO_DATABASE_URL` authority
  even if a data import target is different. Twilight builds requests/models
  but its `ResponseFuture` is not awaited: hidden Twilight 429 resends would
  bypass the gate. Each raw attempt is admitted independently, with a 30-second
  bound. Unknown transport failures stop rather than granting a new lease.
  `staging-migrate --absent-servers` also takes the lane for each read. Its
  `TWO_DATABASE_URL` must name the database it reads, through a login that can
  use the lane only (`sql/verify_send_admission_login.sql`).
- **Guild-config snapshot/restore:** bootstrap constructs
  `GuildConfigDiscordApi::with_admission` from `TWO_DATABASE_URL` before the
  first identity/preflight request, including dry runs. Every authenticated
  request and retry participates. Capture's four bot-token reads are sequential
  so they do not compete with each other. CDN emoji reads and S3 requests do not
  use a bot credential and are not put in this lane. Offline CLI tests may set
  `TWO_GUILD_CONFIG_OFFLINE_TEST=1` only with both explicit validated loopback
  API/CDN endpoints and an absent `TWO_DATABASE_URL`. A supplied authority,
  including an empty/invalid value, is never bypassed by this fixture mode.

- **Preflight (added to main during this change):** live checks require the same
  `TWO_DATABASE_URL`, construct the shared gate and use the raw transport without
  Twilight retries. The explicit validated loopback-only fixture can run without
  a database; if an authority is supplied but unavailable, it is never bypassed.

Website admission remains lazy; no bootstrap migrates or
grants privileges. Loopback fixture validation uses typed IPv4/IPv6 hosts;
IPv6 `http://[::1]:port` is allowed, but nonloopback, userinfo, path/query/fragment
and HTTPS ungoverned origins remain refused.

Loopback fixture constructors are not an operational bypass: sticky and cutover
bootstraps inject admission even when given a loopback proxy. Backup and preflight
without authority can reach only their explicitly validated loopback fixtures;
backup additionally requires its offline opt-in. Do not
activate an old ungoverned binary, legacy bot, or external same-token client
alongside this runtime. Cutover to these guarded versions retains the existing
owner-approved activation/deployment boundary; this code cannot police arbitrary
old/external programs or databases deliberately configured as a second authority.

## Cancellation, crash, unavailable storage and recovery

Permits have **no drop-release**. The database does not hold a
transaction/connection across HTTP. Dropping/cancelling a send, losing the
process, an uncertain exchange, or losing completion storage leaves durable
occupancy. A failed completion cannot silently open another lane: its single
statement either installs the hold and clears occupancy together, or the old
occupied row remains. A lost completion acknowledgement does not justify
replaying the effect. Unknown or old generations are not execution leases.

ActionExecutor's governed GET transport is the read-only exception to caller
cancellation: one task owns admission, headers, bounded body collection and
completion independently of the awaiting fetch. It keeps the original absolute
wire deadline (five seconds if a direct governed caller supplies none), with at
most one additional second for storage settlement. It never retries, publishes a
snapshot, or runs the cancelled caller's continuation. A 429 body is still
collected within the original deadline, and its longer cooldown is committed
before occupancy is released. A stalled admission/completion loses its task at
the bound and leaves any unconfirmed durable outcome occupied; process loss
still uses the lease below. Mutations, generic permit Drop, shutdown publication
rules and the lease duration are unchanged.

<a id="replies-and-reads"></a>
**Replies do not wait for reads.** Discord drops an interaction after three
seconds, but a read may hold the lane for five. `admit_reply` therefore lets a
request on an interaction token (the callback, edits or deletion of the reply, and
follow-ups) take the lane from a read that the same process has on the wire. It
bumps the generation like a lease reclaim, so the read keeps running beside
later requests but can no longer free the lane. A 429 that the read gets later
still extends the hold. Holds, sends and strict claims block a reply as before,
and so does a read of another process, such as an administrative tool. A reply is
a send too, so replies that come at the same moment go one after another.

`get_json_strict_until` and `current_bot_user_id_until` cap the caller’s deadline
at the moderation budget (five seconds max). At cutoff the owner only settles
ready claims or received 429 headers. A timed-out claim transaction discards
its connection without flushing any buffered writes.

Strict admission is an opt-in pre-wire capability. Migration 0473 adds a
pending-settlement generation constrained to match an occupied lane. An
acknowledged strict claim remains blocked across lease expiry and restart until
its exact generation settles atomically with any cooldown. Missing schema or
unsupported implementations refuse strict admission; neither falls back to an
ordinary claim. Old reclaim and completion statements cannot bypass the database
constraint. Uncertain strict attempts, including a crash before sending, need
explicitly authorized, all-consumer-fenced reconciliation with effect and
cooldown evidence; neither startup nor time alone clears the marker. This core
capability does not enable or wire a new sender.

A strict permit returned by a poll crossing cutoff is settled as known unsent.
Cancelling an acknowledged final check also triggers bounded, storage-only
settlement. An unacknowledged claim cannot be cleared. The opt-in
collector retains status and retry headers but omits the body when the body cap
or attempt deadline expires before collection finishes. Only crate-internal
code can validate a mutation. Storage shares the attempt cutoff except for a
governed voice PATCH's definitive 400, 403, or 404: the adapter drops the body
and gives the exact generation up to one fresh second to settle, reporting an
unconfirmed settlement separately from a settled refusal. Voice preflight GETs
carry the longest validated 429 hint to the attempt result without inventing a
delay. None of this authorizes a retry or changes default settlement.

An ordinary held lane carries a 60 s self-heal lease (`in_flight_since_ms`, migration
0419, constant `IN_FLIGHT_LEASE_MS`). The next `admit` past the lease reclaims
the lane with a fresh generation, so the dead holder's late completion lands
as `StaleClaim` instead of releasing the new holder; fresh holders still
block, and indefinite/finite-cooldown holds never reclaim. The lease exists
because a storage outage during completion wedged staging boot forever in
October 2026: every restart's admission was refused and the container never
served. The 60 s value is load-bearing, not arbitrary: one admitted attempt
holds the lane for a single HTTP exchange, and every in-process retry loop is
bounded (5 tries at 5 s plus 500/1000/2000/4000 ms backoffs: under 35 s
all-in), so the same process can never retry the same intent across the lease
boundary. Only a new process past 60 s can reclaim, and those carry new
intents — except the idempotent boot registry PUT and effect-claim-governed
resume paths, which own intent safety at their own layer (nonces, idempotent
verbs, claim fences). A sticky repost that finds the lane taken tries again for
as long as that lasts. Refused reposts take turns: each waits up to half a
second for the lane, and after a refusal none of them asks for five seconds, so
many channels ask no more often than one. It is safe across the lease, because
each try follows a refusal that proves nothing was sent, and it has a new claim
and a new nonce. Cross-restart resend of an uncertain mutation is the
consciously accepted trade for never wedging boot forever. When the lease
column itself is absent (build deployed ahead of migration 0419; the runtime
is DML-only and never self-migrates), `admit` degrades to the pre-lease
take-or-block lane with a one-per-process warning instead of failing boot;
the lease activates on its own once the migration lands. Fence the production
0419 apply: pause every send-lane consumer while 0419 lands, or let migration
0420 stamp legacy-held rows with the apply-time clock first — a legacy stamp of
0 otherwise reads as older than the 60 s lease and the next admit reclaims a
live sender.

Automod tries a refused call again for up to 2.5 s before it counts a message and for
up to 2.5 s before it deletes it. See
[While the send lane is busy](automod-operator-guide.md#while-the-send-lane-is-busy).

<a id="boot-window"></a>
**Boot window.** During the first 120 s after an executor starts
(`BOOT_WINDOW_MS`), the gateway's `current_application_id`, `guild_name` and
`publish_guild_commands` wait for the send lane. The counter and rank roster
pages, rank guild read and scheduled events read opt into the same wait.
Each read or publish gets up to 65 s (`BOOT_ADMISSION_BUDGET_MS`) to outlast
a dead predecessor's 60 s lease. The three website jobs have a 120 s timeout
for the whole run.

Only a `Blocked` refusal before the first send qualifies. The executor polls
every 250 ms (`BOOT_BLOCKED_RETRY_SLEEP_MS`). A waiting job stays out of the
lookup queue and yields to pending gateway calls, including a publish between
roster pages. Gateway reads can queue behind a server lookup. That wait counts
toward the 65 s budget and leaves the read its own 5 s.

Each roster page still sends at most one request. A retry after a Discord
response follows the caller's usual policy. The boot wait never restarts after
a 429 or 5xx. Outside the window, all calls use their usual limits. Ordinary
`get_json` calls, including emergency quarantine and onboarding, keep those
limits even during boot.

Indefinite holds require explicitly authorized reconciliation. There is
intentionally no startup reset or "force send" switch. Before any manual
release, fence **all** credential users, prove the old send cannot continue,
reconcile the effect/provider cooldown, and record evidence for the exact
generation. Do not delete/reset the lane, rotate a credential, or release an
indefinite hold merely because a process is old or a receiver idempotency
claim is stale. Those operations are not authorized by this implementation.
Persist this table across restarts and authority failover; a blank replacement
database is not recovery evidence.

The existing receiver HMAC provisioning, staging/production deployment and
activation holds remain unchanged.

## Verification (no live Discord or production/staging DB)

Service tests require the guarded disposable `TestDatabase` fixture with an
explicit `TWO_TEST_DATABASE_URL` naming the passwordless `agent_test` principal
on `agent-testdb:5432` and a `two_bot_test_*` bootstrap. Each test owns a newly
created database; cross-pool tests open independent pools into that same database.
Only generated fake tokens and loopback mock HTTP are used.

```sh
# Controller compiling commands MUST use the approved cache wrapper.
python3 scripts/cargo_cache.py run -- test -p two-bot-core --features db --test send_admission
python3 scripts/cargo_cache.py run -- test -p two-bot-discord --features db --lib admission_
python3 scripts/cargo_cache.py run -- test -p two-bot-cutover --test send_admission
```

The CI `Test` job runs these. The core cases
cover atomic cross-pool admission, restart/claim persistence, monotonic finite
extension, indefinite/overflow holds, storage failures, cancellation, stale
completion and finite expiry. Mock transport cases cover successful release,
announcement → ActionExecutor/backup blocking, ActionExecutor → announcement
indefinite blocking, per-retry checks, cancellation/restart safety, no pre-send
I/O on storage/configuration failure, and definitive single-attempt 429 despite
completion storage failure. Existing announcement tests retain the single-attempt,
ten-second default, response-bound, scope and unknown-outcome contracts.

Remediation regressions additionally cover fully collected mutation 5xx and
malformed/missing/zero-id success receipts, then prove the persisted fence across
fresh pools, sticky replacement nonces, backup and announcement transports.
Positive valid-receipt cases prove release; read-only 5xx has a separate release
control. The token A/B test holds B, rejects A's caller Authorization override
without occupying A or sending, and observes normal A traffic's bound credential.
Offline configuration tests capture dependency WARN logs with an active control
warning, use only synthetic URL/passfile sentinels in env-cleared child probes,
and prove valid passfile lookup and lazy zero-connection startup are preserved.
A real-binary mock preflight test exercises IPv6 loopback; malformed/nonloopback
origins remain negative controls. Hosted workspace tests run the offline probes
and fixture compatibility tests; the service admission filter runs the new
cross-pool uncertainty/credential-binding cases.
