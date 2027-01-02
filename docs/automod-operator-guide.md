# Automod operator guide

What automod does to a message, what it never does, and where to look when
it does nothing. Deep proofs live in the linked docs; this page is the
map over them.

Safety boundary first: automod inspects only the staging guild unless an
explicit externally supplied live approval exists. It changes nothing about
that scope. Dry-run is the default; only exact `TWO_AUTOMOD_ENFORCE=1`
enforces. A deployment value other than `0` or `1` stays dry-run at boot
and logs one warning. Boot also refuses to start with an invalid automod
configuration, including a missing Owen id, rather than running
unmoderated.

The staff-only `/automod-preview` stays published only while it earns it:
review its audit counts 30 days after it ships to staging, and unpublish it
if there were fewer than 10 legitimate uses or any probing pattern. Removal
is unpublishing one command; its content-free audit rows keep their normal
retention and erasure treatment.

## Filters: what trips, in what order

`AutomodFilter` (`crates/core/src/automod.rs:39`) has six reasons, evaluated
in legacy order (`crates/core/src/automod.rs:37`):

| Order | Filter (`as_str`) | What it matches | Main knobs |
| --- | --- | --- | --- |
| 1 | `bad_words` | Configured phrase, NFKC + lowercase, obfuscation-tolerant | `TWO_AUTOMOD_BAD_WORDS` |
| 2 | `repeated_message` | N identical normalized messages from one author inside the window | `TWO_AUTOMOD_REPEAT_COUNT` (2–20, default 3), `TWO_AUTOMOD_REPEAT_WINDOW_SECONDS` (1–3600, default 30) |
| 3 | `mention_spam` | Explicit mentions at/above threshold | `TWO_AUTOMOD_MENTION_LIMIT` (1–50, default 5) |
| 4 | `invite_link` | Invite schemes and Discord host variants | — |
| 5 | `external_link` | Bare/non-allowlisted hosts | `TWO_AUTOMOD_ALLOWED_DOMAINS` |
| 6 | `attachment_type` | Blocked extensions (lowercase, no leading dot) | `TWO_AUTOMOD_BLOCKED_ATTACHMENT_EXTENSIONS` (11 defaults) |

Order matters for operators reading a verdict:

- A `bad_words` hit returns **before** the repeat observation, so it is
  neither counted toward the repeat total nor treated as a break in the
  streak.
- Messages that a *later* filter matches (invite, mention spam, attachment)
  **are** observed first. Copies below the configured
  `TWO_AUTOMOD_REPEAT_COUNT` threshold report the later filter, and the copy
  that reaches the threshold reports `repeated_message` (copies 1–2, then
  copy 3, at the default threshold of 3), as in legacy
  `["invite_link","invite_link","repeated_message"]`.
- Blank content (empty or whitespace-only after normalization) never counts
  and never breaks a streak.
- Exemptions skip inspection: `TWO_AUTOMOD_BYPASS_ROLE_IDS` (roles) and
  `TWO_AUTOMOD_EXEMPT_CHANNEL_IDS` (channels). All keys, defaults and
  hot/cold classes are in [configuration](configuration.md#settings-catalog).

## Effects: the sanction ladder and what each outcome means

`AutomodEffect` (`crates/core/src/automod_runtime.rs:425`) is the only
vocabulary automod acts in:

- `DeleteMessage` — delete the exact matched message, always first.
- `WarnMember` — the counted ledger row **is** the warning; Discord gets no
  call (`crates/discord/src/automod_activation.rs:316`).
- `TimeoutMember { seconds }` — follows a *confirmed* delete; default 600 s.

The rung comes from `sanction_for`
(`crates/core/src/automod.rs:136`): the highest rung whose threshold is at
or below the violation count (count clamped to ≥ 1). The default ladder
(`crates/core/src/automod.rs:114`) is 1 → delete, 2 → warn, 3 → timeout
600 s; `TWO_AUTOMOD_SANCTIONS` replaces it (must start at violation 1,
unique integer thresholds 1–100).

`PlanOutcome` (`crates/core/src/automod_runtime.rs:432`) tells you why a
plan did what it did:

| Outcome | Meaning for the operator |
| --- | --- |
| `Ready` | Enforceable plan. Execution attempts the delete and any permitted follow-up sanction. |
| `DryRun` | Match recorded capture-only; no target fetch, no count, no mutation. |
| `AlreadyProcessed` | `(guild, message)` already counted; no effects, no second mutation. |
| `Unavailable` | Enrichment, claim or target facts failed; nothing counted or sent. |
| `Protected(reason)` | Owner, Owen, bot or staff-role target: counted per legacy, zero mutations. |
| `SanctionRefused` | Warn/timeout permission or hierarchy refused. The plan still includes the delete; execution attempts it, but no ladder step follows it. |

Two refusal shapes look alike but differ: `Protected` means the *target*
is off-limits (nothing sent at all); `SanctionRefused` means the *bot*
lacked permission or role height (delete attempted, ladder stopped). Both
settle normally with a typed receipt; neither needs reconciliation.

## Repeat windows and expiry: the operational summary

What an operator needs:

- The window cutoff is **inclusive**: with count 4 and a 10 s window, the
  fourth copy landing exactly at the edge trips `RepeatedMessage`; 1 ms
  later it does not.
- The tracker key is `guild:author`. Repeats never pool across authors or
  guilds.
- Expiry runs on the `automod_expiry` job every 60 s
  (`crates/bot/src/automod_gateway.rs:44`) and on CREATE inspection using
  the message clock. It is guild-wide and drops only rows older than the
  window; one row exactly `window` old survives.
- Only CREATEs enter or prune repeat history. Edits re-inspect all other
  filters against CREATE history but record, prune and advance nothing;
  they never award XP.

If repeats seem under-counted after a restart or traffic spike, suspect a
swept tracker plus a preserved-decision replay (same-revision retries replay
the stored IDs/reason code instead of re-running the tracker), not a lost
message.

## Corpus management

The offline golden corpus is the change-detector for matcher behavior:
fixture `crates/core/tests/fixtures/automod_corpus.json`, runner
`crates/core/tests/automod_corpus.rs`. Full inventory rules, the deferred
families and the real-adapter proof map are in
[automod-corpus](automod-corpus.md); read that doc before touching the
fixture.

Operator-relevant rules:

- Add or change a case by editing the fixture JSON with its legacy
  source reference; the coverage test fails if a row loses its mapping,
  so a removed row must go with its mapping, not silently.
- Deferred cases are preserved legacy expectations with a tracking issue,
  not waivers for activation. Green corpus CI proves only the executable
  core expectations; it does not authorize live activation.
- Never copy real guild/member/role/channel IDs, tokens or message content
  into the fixture. Bad phrases, messages, IDs and hosts are synthetic;
  the scrubbed native-rule record keeps behavioral fields only.

## Failure signals and triage

Per-delivery results are `ActivationOutcome`
(`crates/discord/src/automod_activation.rs:86`): `Bypassed`, `Duplicate`,
`Unavailable`, `Completed` (typed receipt; `deleted` is a confirmed REST
result, never an intention) or `Retained`. A `Retained` claim is not settled.
Nothing resends a mutation that may have reached Discord.
[Claims after a crash](#claims-after-a-crash) says which claims a later
delivery finishes and which wait for recorded reconciliation.
Failed strict Discord facts reads have the sampled `automod_facts_read_failed`
warning below as their `Unavailable` signal. A 404 or incomplete snapshot stays
silent, so not every unavailable result has a matching warning.

| Signal | Meaning | Triage |
| --- | --- | --- |
| `automod_config_invalid` (`gateway_failure`) | Boot rejected the automod environment | Check `TWO_AUTOMOD_*` values and `TWO_OWEN_USER_ID`; fix config, restart. Never bypass the gate. |
| `automod_executor_failed` (`gateway_failure`) | REST executor failed to build | Check executor/token/network configuration; no Discord mutation was attempted. |
| Boot warning `TWO_AUTOMOD_ENFORCE is set to a value other than 0 or 1` | Deployment value is neither `0` nor `1`; dry-run in effect | Set the deployment value to exactly `0` or `1`. The "automod activation wired" line (`crates/bot/src/main.rs:643`) reports the boot-resolved `mode` (`dry_run`/`enforce`). |
| WARN `automod_facts_read_failed` with fixed `step` and `cause` | A strict facts read failed; automod keeps the existing `Unavailable`/fail-closed behavior. `step` is `guild`, `bot_member`, `target_member` (also enrichment's author membership) or `message`. First failure then at most one line per 60 s per resolver across all steps/guilds; not a per-delivery count. | For `rejected`, check bot permissions/access; for `rate_limited`, inspect Discord limits; for `unavailable`/`timeout`, inspect upstream/network health; for guard causes, inspect shared executor guard state; for `admission_blocked`, [the send lane stayed busy](#while-the-send-lane-is-busy). No retry or live activation is authorized by this signal. See the [event catalog](observability-event-catalog.md#automod-facts-read-warnings) for fields and sampling limits. |
| `Retained(UncertainDelete)` | Delete response uncertain, or [the send lane stayed busy](#while-the-send-lane-is-busy) and no delete was sent; no follow-up sanction sent | Recorded reconciliation case. Do not resend the sanction by hand; reconcile through the claim ledger. |
| `Retained(UncertainTimeout)` | Delete confirmed, timeout uncertain | Same as above; the delete happened, the timeout is unknown. |
| `Retained(Ledger)`, `Retained(CompletionRefused)` | Store write failed after possible counting | Inspect the claim ledger and DB health; duplicate suppression favors no repeated sanctions. |
| `Retained(RecheckUnavailable)` | A recovered claim's message or author could not be read again | Nothing was sent. Another delivery of the message tries again; without one the message stays up. Check read access to the channel and the `automod_facts_read_failed` signal. |
| `Retained(FenceRefused)`, `Retained(PreserveRefused)`, `Retained(PlanUnavailable)` | Mutation fence, pre-count preservation or planning refused | Nothing was sent. Check store role grants (migrations `0220`–`0223` matrix) and the plan outcome; fail-closed is intended. |
| `Completed` with `SanctionRefused`, `deleted: true` | Warn/timeout refused: bot role too low or missing `MODERATE_MEMBERS` | Raise the bot's role above the target and grant moderation permission; the delete succeeded. |
| `Completed` with `SanctionRefused`, `deleted: false` | Delete rejected before mutation (permission, guard paused/circuit open); no ladder step | Check `MANAGE_MESSAGES` in the channel and executor guard state; the message was not deleted. |
| Expected message untouched, outcome `Bypassed` | Outside the fence (wrong guild, DM, unapproved identity) | Verify the staging guild scope and activation approval; flags alone never widen scope. |
| Expected message untouched, `Completed` with `DryRun` (matched) | Dry-run mode: matched, captured, nothing counted or sent | Check the boot-resolved `mode`; set `TWO_AUTOMOD_ENFORCE` to exactly `1` through the authorized procedure. |
| Expected message untouched, clean `Accept` | Exempt channel/role, automod disabled, or no filter matched | Check `TWO_AUTOMOD_BYPASS_ROLE_IDS`, `TWO_AUTOMOD_EXEMPT_CHANNEL_IDS` and the filter knobs. |
| `two_bot_gateway_prefix_trigger_refused_total{reason="verdict"}` rising | Text automations refused by capture-only verdicts | Expected while automod holds a message capture-only; matched, unavailable, timed-out and uninspected creates all refuse triggers. See the [observability catalog](observability-event-catalog.md). |
| `automod_expiry` job `failure` / `job_consecutive_failures` | Repeat-history expiry tick failing | Check gateway logs and the 60 s supervisor. Idle authors keep stale in-memory rows; verdicts are unaffected because every CREATE re-expires and the window check ignores rows outside the cutoff. |

General rules: never infer REST success from a plan; an uncertain response
is retention, not success. A crash after `mutation_started` is a
reconciliation case, not proof Discord acted. Do not issue SQL against
staging/live services, switch tokens, or redeploy with an unreviewed wiring
change from this guide; use the authorized deployment/containment procedure
(the [runbook](runbook.md#containment-kill-switches-and-feature-flags)
owns stop boundaries).

### Claims after a crash

The worker that owns a claim holds a Postgres advisory lock until the claim is
released, started or settled. Postgres frees the lock when the worker's
connection closes. After a restart Discord replays the messages that the bot had
not checkpointed. Each replay then finds its claim in one of these states:

| Claim in `automod_delivery_claims` | What the replay does |
| --- | --- |
| Another worker holds the lock | Nothing. The claim stays with its owner. |
| Lock free, `mutation_started` false | Takes the claim over and finishes it. Before a match acts, the message, its author and the target protection are read again. A message that is gone, clean or now exempt is settled as `already_processed` with no delete. A message that was already counted is not counted again. |
| `mutation_started` true, no result | Nothing. Discord may have accepted the delete, so nobody sends it again. If the crash came just before the delete went out, the message is still up. Look at the message in Discord and record the reconciliation. |
| Result stored | Nothing. The stored result stands. |

Recovery needs a replay. If Discord cannot resume the session, unfinished claims
stay as they are. If the database host does not notice that a worker's machine
is gone, its lock stays until the connection times out, and the claim waits.
Claims from before this lock existed are never taken over.

### Crash recovery needs a direct connection

The lock belongs to one Postgres session, so the bot's `DATABASE_URL` must connect
directly to Postgres. A transaction pooler such as PgBouncer runs each
transaction on any session it has free. PgBouncer with default settings refuses the
bot's startup settings (`extra_float_digits` and `statement_timeout`), so the bot
cannot connect through it at all. Behind a pooler that accepts or ignores them:

- The lock of a dead worker can stay behind on the pooler's session. Its claim then
  looks owned, so replays do nothing and the message stays up.
- Another worker can take over a claim whose owner is still alive. The first
  owner's later writes are refused, so only one of them gets permission to send.

The bot does not detect a pooler, so check the URL before you turn on automod.
Run this in a terminal with Python 3 and paste the URL at the prompt. The URL is
not shown, stored or sent, and the only output is `direct` or `not direct`:

```sh
python3 - <<'PY'
from getpass import getpass
from urllib.parse import parse_qsl, unquote, urlsplit

try:
    url = urlsplit(getpass("DATABASE_URL (hidden): ").strip())
    options = {key for key, _ in parse_qsl(url.query, keep_blank_values=True)}
    direct = (
        url.scheme in ("postgres", "postgresql")
        and bool(url.hostname)
        and "-pooler" not in url.hostname
        and url.port in (None, 5432)
        and "|" not in unquote(url.username or "")
        and options <= {"sslmode", "channel_binding"}
    )
except ValueError:
    direct = False
print("direct" if direct else "not direct")
PY
```

It knows the pooled forms of PlanetScale (port 6432, or `|` in the user name) and
Neon (`-pooler` in the host). It accepts only the `sslmode` and `channel_binding`
options, because others can change the target. So a direct URL with any other
option, such as `application_name`, also gets `not direct`. It does not connect, so
it cannot see a pooler that listens on port 5432 behind another host name.

Cloudflare never returns a stored secret, so the check covers the deployed bot
only if you checked the value that is stored. If you are not sure, store the
checked value again, [the same way as the dashboard secrets](ops-dashboard.md#access-operator-setup).
The production schema gate does not cover this: it reads its own plan URL.

### While the send lane is busy

All Discord calls of the bot share one [send lane](discord-send-admission.md). It
refuses a call before it is sent while another call runs. Automod tries a refused
call again (`crates/discord/src/automod_lane.rs`):

- It waits up to 2.5 s before it counts a message, and up to 2.5 s again before it
  deletes it.
- After a wait it reads the server's roles, the author and the message again. A message
  that is gone, clean or now exempt stays as it is and settles as `already_processed`.
  One whose author is protected now stays up too. If the change came while the delete
  waited, the message is already counted. The bot needs `Read Message History` in the
  channel to read the message.
- An answer that leaves the outcome open (a timeout, 5xx or 429) is never followed by
  another try.

The message stays up if the lane is busy for longer, or if Discord answers so slowly
that the delete could not end within the 12 s that one delivery has. It also stays up
if the author leaves the server before the target lookup finishes, because automod
cannot verify their roles or protection status. Before the count the claim is released,
and only another delivery of the message acts on it. After the count the claim is
`Retained(UncertainDelete)`. A timeout that follows a delete does not wait.

The gateway processes events in order, so the events behind a bad message wait as long
as it does. That includes everything the voice service answers: room commands such as
`/ping` and `/name`, the room buttons and forms, `/quiet`, `/lobby-note`, the lobby card
and `/music`. The waits of several bad messages add up, so these answers can come after
the 3 s that Discord allows. The welcome buttons and menus, `/reopen` and
`/welcome-preview` are acknowledged at once, but their result waits too. Other slash
commands and buttons do not wait, unless the gateway's queue is full.

A lane whose holder died stays busy for 60 s. After one wait in which no call got through,
automod does not wait for the next 10 s, or until a call gets through.

## Guarded staging rehearsal checklist

The private workflow is dormant. Its startup and recovery steps are unavailable
until the protected job, authority provider and runtime wiring land and the
existing staging gates admit the rehearsal in the sole staging writer's
exclusive window. Synthetic receipts show the contract in CI. The rehearsal
uses a fresh isolated session with dedicated intents and session resume,
member intake, enforcement, registry sync and interaction dispatch off.

The dormant operator entry checks GitHub's runner metadata against the
authenticated Actions run before handing the approved serving selection to
the rehearsal caller. `runStagingAutomodProtectedHost` accepts injected readers
for the existing lease, action approvals, local Worker bindings and staging
inventory, along with a private invoker. The rehearsal pins the AutoMod
workflow's own protected main identity. A separate dispatching workflow supplies
its own identity, so it cannot call this path.

Before activation, review direct dispatch and wire the adapters in the protected
job. The approved plan pins the inventory producer's workflow SHA and run ID.
Supply an inventory reader that authenticates the successful protected-main
staging ownership inventory run, attempt 1 and its named artifact. The first
admitted action needs an observation at most 60 seconds old within the caller's
action deadline.

The private `TwoBotContainer.bindProtectedAutomodAuthority` source seam
reads the durable issued lease under the existing ownership gate, including
after expiry while the lease is held. It uses the existing staging ownership
control bearer and checks each independently authenticated approval read.
The protected integration still needs a sanctioned caller for lifecycle
issuance and a protected source of the separate `start` and `recover` records.
Bind those reads through the operator entry and its existing deadlines.

- [ ] **Confirm existing admission evidence.** Check the stopped staging
  baseline, verified recovery, database and gateway proofs, moderation
  eligibility, cleanup reserve and affirmative registry absence with spare
  capacity. Voice selection or flags disqualify the window. Publication
  evidence must show the full registry delta and positive scoped readback.
- [ ] **Pin the run, lease and serving candidate.** Record the protected
  `staging` job link, `runId` and `runAttempt` (the runner accepts attempt 1).
  Compare the original lifecycle-issued lease with the protected job context,
  the staging owner and the serving candidate. Match `deploymentId` to the
  serving Worker version ID and `sha` to the candidate's full build SHA
  (`CONTAINER_RELEASE`). Match the fixed staging application and guild in the
  protected context and both action approvals. Retain the full lease tuple
  (`environment=staging`, `purpose=automod-preview`, `phase=active`, `runId`,
  `runAttempt`, `deploymentId`, `sha`, `epoch`, `acquiredAt`, `expiresAt`).
  Each approval must bind its own action (`start` or `recover`) to that tuple.
  A missing or invalid approval denies its own action. An independently valid
  `recover` approval remains usable if `start` approval is unavailable.
- [ ] **Record both outcomes.** Check each bounded `two-bot-staging-automod-job.v1`
  receipt for staging, the expected action, the exact original lease and a
  canonical UTC `observedAt` at or after `acquiredAt`. Confirmation requires
  HTTP 2xx and a matching `verdict=passed`. Record the runner's action results.
  A receipt failure code, if available, is diagnostic. A refusal before
  admission has no action or lease. Mark missing, unreadable or mismatched
  evidence unconfirmed. Retain metadata only, with credentials and member
  data excluded. The protected runner attempts `recover` after every startup
  attempt, even if startup fails or its reply is lost.
- [ ] **Stop safely after an unconfirmed startup.** Keep the original lease
  and journal hold, even after expiry. The protected runner uses separate
  recovery approval and fresh same-lease cleanup authority or durable
  same-lease completion. Leave the hold in place after failed or unconfirmed
  recovery and keep competing uses out. The Worker owns cleanup retries on the
  original tuple. A GitHub job rerun is refused. Never rerun startup, replace
  the lease, clear the journal or remove a registry entry by name. A client
  timeout or abort proves only the wait ended.
- [ ] **Verify cleanup.** A matching recovery pass confirms the Worker
  verified durable cleanup and lease retirement. After publication intent,
  the Worker requires same-lease drain of publication and startup, confirmed
  stop, and independent registry absence. With a durable publication receipt,
  the Worker may remove only its exact command ID and version and must confirm
  absence in list and detail. With a lost publication receipt, the full
  registry must match the saved absent baseline. A present command without
  durable attribution keeps the hold. A journal-proven unused reservation
  instead requires confirmed stop and independent stopped readback before
  durable retirement and release.
- [ ] **Close with the recorded evidence.** Retain the exact run and attempt,
  both receipt outcomes and the matching recovery receipt when confirmed.
  Keep the rehearsal open if recovery fails or its receipt is unconfirmed.
  For example, the Worker fails recovery if its independent absence read is
  lost after a successful delete. Close as passed only with both matching
  passes. With confirmed recovery and failed or unconfirmed startup, close as
  failed with cleanup confirmed.

## Verification commands

Docs-only change: run the checks that cover it, and report only runs seen.

```sh
cargo fmt --all -- --check
python3 -m unittest discover -s scripts -p 'test_cutover_doc_links.py' -v
```

Deeper behavior proofs belong to their owning docs; run the suite your edit
touches (hosted CI runs the same files):

```sh
python3 scripts/cargo_cache.py run -- test -p two-bot-core --test automod_corpus -- --nocapture
python3 scripts/cargo_cache.py run -- test -p two-bot-core --test automod_repeat_expiry
```

On the persistent controller, compiling Cargo commands go through the
cache wrapper from your own workspace (see the [Cargo pool](operations/00_development.md#verification-github-actions-first));
`cargo fmt` does not compile and runs directly. Never point tests at
staging or production data; the corpus and repeat suites need no database,
Discord request, network or wall clock.
