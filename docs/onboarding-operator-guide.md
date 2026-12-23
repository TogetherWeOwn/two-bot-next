# Onboarding operator guide

How to run, check and triage the member-onboarding flow. This guide changes
no behavior.

## Gate modes

`OnboardingMode` (`crates/core/src/onboarding.rs:49`) selects the welcome flow.
`TWO_ONBOARDING_MODE` is deployment-only (`env_only` in
[configuration.md](configuration.md)); stored rows never override it
(`crates/bot/src/onboarding.rs:130`).

| Mode | Value | Behavior |
|---|---|---|
| Legacy (default) | unset, empty, or `legacy` | Game-role picker plus hub routing. Level reward-role writes allowed. |
| Session | `session` | Roleless two-pick routing plus goodbye. Suppresses **all** role writes structurally: no game-picker handler is routed there, and leveling reward writes are off (`level_role_writes_allowed`, `game_picker_allowed` in `crates/core/src/onboarding.rs:78`). |
| Anchor | `anchor` | One-message Sunday Squad welcome. The picker stays live but silent: the welcome attaches nothing, not even a footer. |

`OnboardingMode::VALID` is exactly `legacy`, `session`, `anchor`
(`crates/core/src/onboarding.rs:62`).

### `OnboardingGates::from_map` env surface

Read `crates/core/src/onboarding.rs:119` as the authority. `from_env`
(`:114`) reads the same two keys from the process environment.

- `TWO_ONBOARDING_MODE`: unset, empty, or `legacy` means legacy;
  `session` or `anchor` select their mode. Any other value fails closed:
  `TWO_ONBOARDING_MODE must be exactly "legacy", "session" or "anchor"
  when set, got {value:?}`.
- `TWO_ONBOARDING_DRY_RUN`: unset or `0` means live; `1` means dry run.
  Anything else — including `true`, `yes`, `on`, `TRUE`, `""`, `01`,
  `" 1"` — fails closed: `TWO_ONBOARDING_DRY_RUN must be exactly "0" or
  "1" when set`. The error names the variable and never echoes the value.

Dry run is per-mode, not a universal mute (`crates/core/src/onboarding.rs:97`):
it suppresses game role writes, legacy/anchor welcomes and session
goodbyes. Roleless session welcomes and session-picker acknowledgements and
routing records still run. A bad deployment value is a fatal startup
failure (`onboarding_gates_invalid` on `/readyz`; see [Failure signals](#failure-signals-and-triage)).

### Per-mode channel config

`OnboardingConfig::from_map` (`crates/discord/src/onboarding_config.rs:62`)
adds the deployment routing fields. At the raw config API a missing
`DISCORD_GUILD_ID` returns `Ok(None)` — disabled, never falling back to a
production guild or channel — but that path is unreachable in the running
bot: `OnboardingRuntime::new` always fills `DISCORD_GUILD_ID` from the
gateway `GUILD_ID` (`crates/bot/src/onboarding.rs:201`), the Worker never
forwards `DISCORD_GUILD_ID` (absent from `FORWARDED_DISCORD_IDS`), and a
`None` config would fail closed as `RuntimeError::Config` (`:238`).
Unsetting `DISCORD_GUILD_ID` does not disable onboarding in the bot.

- Anchor mode requires `DISCORD_ANCHOR_WELCOME_CHANNEL_ID`, else
  `Missing("DISCORD_ANCHOR_WELCOME_CHANNEL_ID")`.
- Session mode requires `DISCORD_SESSION_LOOKING_TO_PLAY_CHANNEL_ID` and
  `DISCORD_SESSION_LOBBY_VOICE_CHANNEL_ID`, else `Missing` for the absent
  key. The two-option catalog is built per guild from those ids
  (`build_session_picks`); the `STAGING_*` constants in
  `crates/core/src/onboarding.rs:44` pin the staging proof only.
- `DISCORD_LANDING_CHANNEL_IDS` and `DISCORD_GOODBYE_CHANNEL_IDS` are
  comma-separated nonzero snowflakes (`channel_ids` there): surrounding
  whitespace and empty entries are skipped; `0`, negative, non-numeric or
  overflowing entries fail closed with `InvalidId`. A conflicting legacy
  `DISCORD_GUILD_ID` alias fails closed (`crates/bot/src/onboarding.rs:193`).

Stored hot overrides merge per event from a consistent snapshot
(`crates/bot/src/onboarding.rs:215`): landing/goodbye/anchor/session
destinations refresh live; mode and guild identity never come from stored
rows. A stored `TWO_ONBOARDING_DRY_RUN` rendering merges only when it is
exactly `0`/`1`; a legacy row (`true`, `on`, …) keeps the deployment value
and logs `stored TWO_ONBOARDING_DRY_RUN must be exactly "0" or "1" when
set; keeping deployment value` (key only, never the value). Deleting a
stored row restores the deployment default. The Container receives these
keys through the Worker allowlists: `TWO_ONBOARDING_MODE` and
`TWO_ONBOARDING_DRY_RUN` are in `FORWARDED_FLAGS`, the landing, goodbye,
anchor-welcome and session channel ids in `FORWARDED_DISCORD_IDS`
(`wrangler/src/container-env.ts`). Adding a Worker var alone does not
configure the container (see [runbook.md](runbook.md#logs-and-keepalive)).

## Private welcome preview

Run `/welcome-preview` in the configured server with **Manage Server**. It is
always discoverable, even when welcome delivery is off.
The response is private and starts with **Preview — not a delivery**, the mode,
and fixture identity. It renders the current welcome body and picker through
the same renderer as a newcomer join, with the current stored channel overrides
and deployment mode. It does not edit configuration or send a test welcome.

The fixture is the fixed synthetic, roleless newcomer `765432109876543210`.
Its display name is never resolved or rendered; its mention is inert because the
response disables all mentions. No real member (including the invoker) is fetched.
There are no role grants, channel posts, prompt/funnel records, invite reads,
voice moves or audit-store writes. Preview menus are visual samples only; their
submissions must not run the live picker. Use the ordinary newcomer menu for
real selections.

A dry-run legacy/anchor preview explains the skip; session mode still renders,
matching its live dry-run behavior. A missing landing slot shows an explicit
marker instead of a blank response. Invalid or unavailable settings return a
private retry message without echoing stored values. Fix configuration through
the existing admin path, then try again. An unconfirmed initial acknowledgement
is never retried.

Set **check-delivery** to **True** to show where delivery would post using the
bot's current access. The check reads the bot's guild, roles, membership and
configured channels. It reports **postable** with the first eligible
destination, **unavailable** when delivery is disabled or no destination
can be used, or **unknown** when settings or Discord evidence cannot be
verified. The result reflects access at the time of the check. Leaving the
option off shows the configured destination without querying Discord access.

## Reopen onboarding from #start-here

Members can also run `/reopen` in the configured server away from the start
panel. Leave `kind` blank to open Games in Legacy or Anchor mode and Session
in Session mode. Members can still choose **Games** or **Session** explicitly.
An unavailable choice returns private guidance. Opening the private picker
makes no role or channel changes.

- After deployment, check pins and search channel history for an older unpinned **Open onboarding** post. If a post exists, pin it. Otherwise run `two-bot commands onboarding-entry CHANNEL_ID --apply` with the [command CLI bindings](command-publish.md). Add `--allow-live-guild` in TWO. Pin the reported message. To roll back, delete the post.
- For smoke, accept the rules, open the private picker as a regular member and complete a pick. Confirm both [onboarding counters](observability-event-catalog.md#gateway-metric-event-labels) increase in [`/ops/metrics`](runbook.md#logs-and-keepalive). Use scrape history across restarts.

## Prompt decisions

`decide_prompt` (`crates/core/src/onboarding.rs:157`) runs in legacy check
order: bots first, then the rules gate, then the guard that lasts one stay (a processed goodbye clears it, so a rejoin is welcomed again).

| Inputs | Decision |
|---|---|
| `is_bot` | `Skip(Bot)` — before anything else. |
| `pending` (still gated) | `Skip(StillPending)`. |
| `already_prompted` | `Skip(AlreadyPrompted)`. |
| none of the above | `Prompt`. |

`welcome_trigger` (`:183`) decides which gateway events may prompt: an
ungated join (`Joined { pending: false }`) may prompt; a gated join
(`Joined { pending: true }`) prompts nobody and waits for the
`pending: true -> false` member update (`GateCleared`), which may prompt.
The router calls `decide_prompt` next, so a stale `pending` still cannot
slip through.

`adjudicate_welcome` (`:1100`) then decides the post:

- Legacy or session mode with no postable landing channel: `Skip` with
  reason `no_landing_channel`.
- Dry run in legacy or anchor mode: `Skip` with reason `dry_run`. Session
  welcomes still post in dry run because they never grant roles. These
  reasons are `WelcomeEffect` values asserted in core tests, not log lines:
  the bot runtime returns `Ok(())` silently on these paths (see
  [Failure signals](#failure-signals-and-triage)).
- Legacy posts the legacy copy with the games picker; session posts the
  session copy with the session picker; anchor always posts the anchor copy
  to the anchor channel with **no** picker. Mentions name exactly the new
  member; roles and everyone are never allowed.

The executor acquires the store prompt guard (`begin_prompt`) before
sending and records only after Discord accepts; a failed send drops the
guard without a marker, so the next event retries. `has_onboarding_prompt`
is a read fast path, not a send claim. The guard serializes
join/gate-clear sends but is not exactly-once across a crash between
Discord acceptance and the Postgres commit. The next start closes the queue
row of such a welcome as `interrupted` and records the marker with the source
`channel:unconfirmed`, so no event of the same stay sends a second one. If the
first never arrived, that stay has no welcome. A member who opted out or whose
record is gone gets no marker. An opt-out also deletes the marker of a welcome
that did arrive. That stay then has no
[recorded join](#a-message-needs-a-recorded-join) either, so it gets no second one.

## Game-picker selection

`plan_game_selection` (`crates/core/src/onboarding.rs:429`) turns "the
member ticked these boxes" into "grant these roles, link these channels".
It is pure: no Discord, no database. First occurrence wins for known and
unknown keys alike; unknown keys are reported in `unknown_keys` and never
routed.

`resolve_destination` (`:395`) resolves one pick against live visibility:

- Primary visible: route the primary, not degraded.
- Primary dark but fallback visible: route the fallback and count it in
  `degraded_count`. Non-zero degraded means members are being sent to the
  hub because the real room is still dark — it surfaces in the weekly
  numbers.
- Neither visible: keep the role but route nowhere. These picks appear in
  `unavailable_keys` and, on the funnel row, under the `unavailable` key
  (present only when at least one pick has no route). A hub-by-design pick
  (no primary) routed to the hub is **not** degraded.

`channel_ids` lists visible channels in first-submission order, deduped.
`game_picker_reply` renders the post-grant reply: no reachable room says
`Game roles saved.` plus one `No channel is available to you right now.`
line per pick; otherwise `Done. Here is where to go:` plus one
`{emoji} **{label}** → {link}` line per destination.

`adjudicate_game_select` (`:602`) adjudicates one submission:

- Session mode returns `None`: the router must not route the game select
  there at all.
- Dry run returns empty role deltas with `Dry run: no roles were changed.`
  and records nothing.
- A raw empty grant is the clear branch: held game roles are removed, the
  reply is `Cleared your game roles. Open the menu again whenever you
  like.`, and no funnel rows are written. A nonempty grant with no
  recognized keys is not a clear: every role is preserved, nothing is
  recorded, and the ephemeral reply invites a retry from a fresh menu.
- Otherwise roles are matched to the menu exactly (unticked held game roles
  are removed), the reply is ephemeral (only the clicker sees it),
  `record_selected` is true and `record_routed` is true only when
  destinations exist. The reply and plan are provisional until the
  executor re-resolves visibility after successful role writes — a
  just-added role can itself reveal the channel to link — so after role
  writes it reloads `MemberAccess`, recomputes visible channels, and calls
  `plan_game_selection` before replying or recording. On role failure the executor replies `I could not set those
  roles - my own permissions are wrong. Staff have been notified in the
  logs.` and records nothing.

Static select ids: `two:onboarding:games` and `two:onboarding:session`
(`GAME_SELECT_ID`, `SESSION_SELECT_ID`).

Session picks (`plan_session`, `:737`) are roleless by construction — no
role field exists. Valid picks route in catalog order; unknown keys are
skipped with a stale-key retry note; empty or wholly unroutable
submissions link nothing. Re-selecting the same option yields a
byte-identical acknowledgement (the idempotency the acceptance asks for).
A routed plan records `channel_routed` with source `session-picker`; there
is deliberately no `game_roles_selected` row and no dry-run branch (the
picker always answers).

Before routing selected session destinations, the runtime reads fresh member,
role and channel evidence. The voice lobby's **Join voice now** recommendation
requires effective **View Channel + Connect** on a voice or stage channel (types 2 and 13), using
@everyone, combined-role and member-overwrite precedence, including the existing
owner/administrator semantics. A visible lobby with Connect denied is unavailable:
it contributes no actionable voice link or successful voice-route fact. If the
text pick is also selected and accessible, it still routes, with `join-voice`
listed under `unavailable`. Only selected destinations are read, once per channel;
deduplication, catalog order and stale-key handling are unchanged. This is a
recommendation filter, not a permission grant, capacity forecast or guarantee of
a future join. Text/forum game-hub visibility remains View-only; welcome posting
still uses its existing View/Send check and does not require Connect.

Sunday Squad (`SUNDAY_SQUAD`, `:875`): Fall Guys, one hour, every Sunday
20:00 America/New_York (wall-clock, so the US-DST weeks are 169/167 hours,
not 168). Far welcomes name the next occurrence with a relative
`<t:...:R>` timestamp; near (under two hours) and live welcomes say it is
happening right now. Goodbyes are session-only
(`adjudicate_goodbye`, `:1206`): other modes return `None`; dry run and
missing-channel skips post nothing; posts render the leaver's name as plain
text under `MentionPolicy::None` (empty parse even for mention-like
usernames) — the person who left is never pinged.

## Failure signals and triage

Check `/health` and `/readyz` first, then Worker **and** container logs
([runbook.md](runbook.md#is-it-alive)). Never dump env values, tokens, or
member data into evidence.

| Signal | Meaning | First action |
|---|---|---|
| `/readyz` `gateway_failure` class `onboarding_gates_invalid` (`crates/bot/src/gateway_failure.rs:85`) | Deployment `TWO_ONBOARDING_MODE` / `TWO_ONBOARDING_DRY_RUN` value rejected at boot. | Fix the deployment value to the exact surface above; redeploy through the approved path. Do not retry with another credential. |
| `/readyz` `gateway_failure` class `onboarding_init_failed` (step `onboarding_init`, `crates/bot/src/main.rs:526`) | Onboarding init failed: missing/invalid per-mode channel, failed `/users/@me` identity probe, or conflicting `DISCORD_GUILD_ID` alias. The `from_map` detail is erased at `crates/bot/src/onboarding.rs:202` (every error maps to `RuntimeError::Config`), so no `Missing`/`InvalidId` text ever reaches the operator. | Supply the mode's required channels as nonzero snowflakes; confirm the guild alias matches the gateway `GUILD_ID`; check the identity probe. |
| `two-bot preflight` exit 2 `invalid TWO_ONBOARDING_MODE or TWO_ONBOARDING_DRY_RUN` (`crates/bot/src/preflight.rs:209`) | Same rejection, caught before any Discord REST. | Same fix; no Discord checks ran. |
| `two-bot preflight` FAIL `level reward coverage` | Onboarding permits level-role writes (legacy/anchor, not dry run) but `--level-role-ids` was not supplied. | Supply `--level-role-ids` from the guild's `level_role_rewards` export, including an explicit empty CSV when none. Not required in session mode or dry run. See [preflight.md](preflight.md#database-backed-level-rewards). |
| `two-bot preflight` channel/role FAILs | Denied, missing, wrong-guild, wrong-type channel; missing/managed/high role. Administrator does not bypass hierarchy. | Fix overwrites, hierarchy (bot's highest role must sit above every game/level role) or config; see [preflight.md](preflight.md#checks). |
| `stored TWO_ONBOARDING_DRY_RUN must be exactly "0" or "1" when set; keeping deployment value` (error) | Legacy stored dry-run row refused; deployment value kept, job keeps running. | Clean the stored row to `0`/`1` or delete it (restores deployment default). Never log or paste the stored value. |
| `onboarding picker configuration unavailable after defer` (warn) | Settings/config failed after the 2.5 s defer; the member got an honest `couldn't load the menu configuration` edit. Terminal: no role or success writes. | Check settings-store health and deployment config; ask the member to re-open the menu. Do not replay roles. |
| `onboarding picker failed; attempting deferred error reply` (warn, with handler) | Selection processing failed after defer. Role failures reply with the permissions message; other failures ask for a fresh menu submission. | For role failures check Manage Roles plus role positions; otherwise check member/channel reads and Discord status. A delivered error reply is terminal; only a failed error edit stays retryable. |
| `gateway onboarding job invalid` (warn) | Worker-built job failed to serialize. | Record the revision; do not restart to clear it. Escalate with the log line if it repeats. |
| Silent skip: bot / still-pending / already-prompted; gated join with no later gate-clear | `decide_prompt` / `welcome_trigger` working as designed. | No action. Gated members prompt when `pending` flips true → false. |
| Silent skip: welcome/goodbye simply absent, nothing logged | No postable destination (none configured or bot lacks View/Send/Embed), or dry run (legacy/anchor welcome, any goodbye). `welcome()`/`goodbye` return `Ok(())` with no log line (`crates/bot/src/onboarding.rs:490,506,425`); the `no_landing_channel` / `no_goodbye_channel` / `dry_run` reason strings live only in core `adjudicate_*` effects, never in logs — do not grep for them. | Check the mode's channel config and the bot's effective channel access via preflight. Dry run needs no action; session welcomes still post. |
| `command runtime parked; onboarding runtime disabled` (warn, `crates/bot/src/main.rs:535`) | The command runtime failed to build, so onboarding is off. Causes include invalid feature gates, invalid moderation gates, invalid send admission, REST executor build failure, or ticket runtime init failure (`crates/bot/src/command_runtime.rs:425,437,471,478,496`). | Read the `... command runtime disabled` warn logged just before — it carries the reason — and fix that cause; onboarding resumes with the runtime. |
| Picker reply `No channel is available to you right now.` with saved roles | All picks unavailable (hub also dark). | Check channel visibility/overwrites; roles are correctly kept. |
| Rising `degraded` in `channel_routed` rows | Primaries dark, members routed to the hub fallback. | Open or re-expose the real rooms; the count is the signal. |

Delivery notes: at most 32 unfinished durable rows per shard owner with at
most two onboarding workers; worker errors stop the essential runner and
restart reclaims interrupted workers (at most three attempts per job).
Exhaustion fails closed until an authorized correction resets that job —
never substitute credentials or restart-loop to hide a
permissions/configuration failure.

A join or leave that finds the queue full is refused and its checkpoint stays
put. The runner works off accepted jobs for up to 30 seconds, then stops, and the
next start receives the refused event again if Discord still resumes the session.
It takes no new job after 20 seconds and starts no message after 23. A message put
off this way goes back to `pending` and the attempt does not count. A failure, a
crash or a job still running when the 30 seconds end does count. A long backlog
takes several such starts, and a ready gateway does not mean the backlog is done.

A row whose message may already have arrived is closed as `interrupted`, with
the warning `onboarding message outcome unknown; not sent again` and its job
id. Interaction callbacks are never replayed after a process restart
(`interrupted` receipt); the member re-submits from a fresh menu.
`completed` means worker handling ended, not that a message was sent.

`queued onboarding message not sent` (warn) names a job that was completed
without its message. Do not reset the row. Its `reason` is one of:

- `no proof that it is for the current stay`: the bot has no
  [recorded join](#a-message-needs-a-recorded-join) for the stay the member is in,
  they left since, or the stay began before a deletion they asked for. A rejoin has
  a row of its own.
- `the member may be back`: Discord still finds them in the server, and does not
  give the join time of the stay that ended. The leave still ends the old stay, so a
  rejoin gets its welcome.
- `it does not say who left`: a goodbye from a version before 21 October 2026.
- `no proof of the stay that ended`: the bot has no
  [proof](#a-goodbye-needs-proof-of-the-stay) of that stay, its record is gone, a
  later join or leave replaced it, or the stay began before a deletion that the
  member asked for.

### A message needs a recorded join

The bot sends a welcome or a goodbye only for a stay whose join it saw, and only
while that join is on record.

- For a welcome, Discord has to give the same join time for the member now. If it
  gives none, or one that is up to a second off, the stay also needs
  [proof](#a-goodbye-needs-proof-of-the-stay).
- A goodbye always needs proof of the stay.

An erasure and an opt-out delete the record, and nothing tells the stay from an
older one afterwards. So the rest of that stay brings no message, also after the
member opts in again, accepts the rules or uses the picker. `/reopen` and the start
button work as before. The next join is a normal one.

`backfill` also writes join times, from the member list and from old logs. Those do
not count.

### A goodbye needs proof of the stay

The bot says goodbye to a member only if it saw their whole stay: a join with the
time that Discord gave, every member event since, and the leave. Otherwise a leave
or a rejoin may be missing, and it cannot tell the stay from an older one. Then it
sends nothing. After a completed `/privacy delete` request, the join also has to be
later than the deletion.

The proof is `members.stay_proven`. It is true from the join on, and a restart that
resumes the gateway session keeps it. The member list that Discord sends at the
start of a session proves nothing. These end the proof:

- A new gateway session. The bot starts one after each `erase-member` in the server.
  It also starts one after each resumed start if voice rooms, `/music` or live
  snapshots for the website are on. So with one of those on, a member who joined
  before the last restart gets no goodbye until they join again.
- A gap in the sequence numbers, or Discord reporting that the server is
  unavailable.
- An erasure or an opt-out. Opting in again does not bring the proof back.
- A restore from an archive, or a rollback import. These also end the proof of a
  goodbye that is in the queue.
- An earlier version that ran in between.

Only a new join with a time from Discord starts a new proof. Joins from before
migration 0509 have none, so after the update only new members get a goodbye. A
goodbye that is already in the queue otherwise keeps the proof it was queued with. It
still needs its leave and join on record. So if the member joins again before it is
sent, only the goodbye of the later stay can go out.

Do not set `members.stay_proven` or `gateway_sessions.verified_checkpoint` by hand.
A wrong value can post the name of a member whose data was deleted.

### Queued messages and `erase-member`

Follow [the erasure procedure](privacy.md#procedure). Neither the command nor the
bot checks that the gateway is paused.

- An erasure waits for a message that is on its way. If that takes longer than its
  5-second lock timeout, the erasure fails and changes nothing. Run it again. The
  scheduled job for `/privacy delete` requests tries again on its next run.
- A goodbye from a version before 21 October 2026 does not say who left. Each one
  can hold the erased member's username, so `erase-member` and the scheduled job
  delete all of them in that server, whatever their state. The dry run counts them.
  This version never sends them, so no message is lost.
- Versions before this one leave the member's queue rows and those goodbyes in
  place. Run the command again with this version to delete them. If its gateway
  starts first, it completes them without a message, because the member's record is
  gone.
- Discord can deliver a join or leave late. It keeps the event while the gateway is
  paused, and delivers it when the bot resumes its session. After a completed
  `/privacy delete` request the bot compares the time of the join with the time of
  the deletion and sends nothing for an older stay.
- `erase-member` leaves nothing to compare with. It also deletes the member's own
  completed request. So it ends the saved gateway session of the server in the same
  transaction. The next start begins a new session, and Discord delivers nothing from
  before it.
- This also costs other members of the server. The new session ends the
  [proof](#a-goodbye-needs-proof-of-the-stay) of every stay in it, and what Discord
  still held for the old session is lost. A member who joined in the pause has no
  [recorded join](#a-message-needs-a-recorded-join), so they get no welcome and later
  no goodbye. They can open the picker themselves. A member who left in the pause
  gets no goodbye, and the bot does not record the leave. Keep the pause short.
- If the bot runs during the erasure, its next save stops it with
  `saved gateway session is gone; checkpoint unchanged`. It stores nothing from the
  old session and begins a new one when it starts again.
- An erased member who never left gets no message for that stay, whatever they do.
- A restore or a rollback import can bring back the old session and the member's
  recorded join, and with it a welcome. Repeat the erasure before the gateway starts,
  as [the privacy guide](privacy.md) says for restored records.
- Versions before this one leave the session in place, and save it again if they run
  during the erasure. Run the command again with this version before its gateway
  starts.

### Rollback

A rollback is unsafe while the queue has open rows. Older versions make none of
these checks:

- They send a queued welcome into a later stay, a goodbye to a member who is back
  and a goodbye that does not say who left.
- They send a message for a member whose record is absent, also after an erasure.
- They send a goodbye without proof of the stay.
- They send an uncertain message again, and record no marker for it.
- Their erasures leave the member's queue rows and the saved gateway session in place.
- They end the [proof](#a-goodbye-needs-proof-of-the-stay) of every stay. After you
  return to this version, only members who join from then on get a goodbye.

Let this version empty the queue before you roll back. If it cannot, check for
`running` rows whose payload starts with `{"interrupted_interaction":"send"`. A
version that does not write the `onboarding message outcome unknown; not sent again`
warning sends such a message again. On the third attempt it marks the row `failed`
and stops, and so does every later start. The message may already have arrived, so
the authorized correction sets the row to `interrupted` and its payload to `NULL`,
never back to `pending`.

## Operator commands

Every flag below was run for this guide; nothing here is invented. Full
coverage and exit-code tables live in [preflight.md](preflight.md).

```sh
two-bot --help
two-bot preflight --help
two-bot preflight [--json] [--level-role-ids CSV]
```

`preflight` issues GET requests only through the governed transport, never
sends messages or grants roles, and live requests require the runtime
`TWO_DATABASE_URL` admission authority. Exit 0 is PASS/WARN only, 1 is
FAIL, 2 is bad invocation or config. `--level-role-ids` takes the guild's
exported `level_role_rewards` role ids; pass an explicit empty CSV to
assert none. `DISCORD_PREFLIGHT_API_BASE` is a loopback-only test seam —
never set it in a real deployment.

`two-bot` has no `serve` or `restart` subcommand: bare `two-bot` runs the
gateway/HTTP service ([runbook.md](runbook.md#start-here)). Backup
`--help` prints the shared operator usage (no per-subcommand help text).

## Verification

```sh
cargo fmt --all -- --check
python3 scripts/cargo_cache.py run -- test -p two-bot-core --locked --lib onboarding
python3 scripts/cargo_cache.py run -- test -p two-bot-discord --locked --lib onboarding_config
python3 scripts/cargo_cache.py run -- test -p two-bot --locked --test preflight -- legacy_requires_an_explicit_reward_export_but_session_does_not help_and_invalid_arguments_need_no_credentials_or_network
python3 scripts/cargo_cache.py run -- test -p two-bot-core --locked --test reference_docs
two-bot --help
two-bot preflight --help
```

Results on this head: fmt clean; core onboarding 43 passed; discord
`onboarding_config` 3 passed; preflight onboarding-relevant 2 passed;
`reference_docs` 7 passed (so [configuration.md](configuration.md) is
current); both `--help` outputs print the preflight usage quoted above
(`two-bot preflight [--json] [--level-role-ids CSV]`, exit 0, no
credentials needed).
