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
  `plan_game_selection` before replying or recording.
- If the first role change fails, the picker replies with a permissions
  error and records no selection or route. If a later change fails,
  earlier changes stay in effect. The reply lists applied changes and
  pending changes separately and names unavailable games on their own
  lines. Ask the member to reopen the menu and resubmit their desired
  available games. For a pending removal, check whether the member still has the role.
  Only successful grants are recorded as a selection, subject to privacy
  settings. No route is recorded for a partial result.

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
not 168). Until the start, welcomes name the next occurrence with a relative
`<t:...:R>` timestamp. From the start until the end they say it is happening
right now. After the end they name the next Sunday. Goodbyes are session-only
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
| `the role of a game in the picker no longer exists` (warn, with game and role) | A selected game's role was absent from the guild role list. The bot logs this warning before changing roles. If Shooters is missing and Discord returns 403 on the first grant (Survival), no roles change and the reply mentions only permissions. | Check for subsequent picker errors. Before concluding the selection succeeded, verify which roles changed and what reply the member received. Recreate the missing role and update its ID in `GAME_PICKS` (`crates/core/src/onboarding.rs`), or remove the game there. |
| `gateway onboarding job invalid` (warn) | Worker-built job failed to serialize. | Record the revision; do not restart to clear it. Escalate with the log line if it repeats. |
| Silent skip: bot / still-pending / already-prompted; gated join with no later gate-clear | `decide_prompt` / `welcome_trigger` working as designed. | No action. Gated members prompt when `pending` flips true → false. |
| Silent skip: welcome/goodbye simply absent, nothing logged | No postable destination (none configured or bot lacks View/Send/Embed), or dry run (legacy/anchor welcome, any goodbye). `welcome()`/`goodbye` return `Ok(())` with no log line (`crates/bot/src/onboarding.rs:490,506,425`); the `no_landing_channel` / `no_goodbye_channel` / `dry_run` reason strings live only in core `adjudicate_*` effects, never in logs — do not grep for them. | Check the mode's channel config and the bot's effective channel access via preflight. Dry run needs no action; session welcomes still post. |
| `command runtime parked; onboarding runtime disabled` (warn, `crates/bot/src/main.rs:535`) | The command runtime failed to build, so onboarding is off. Causes include invalid feature gates, invalid moderation gates, invalid send admission, REST executor build failure, or ticket runtime init failure (`crates/bot/src/command_runtime.rs:425,437,471,478,496`). | Read the `... command runtime disabled` warn logged just before — it carries the reason — and fix that cause; onboarding resumes with the runtime. |
| Picker reply `No channel is available to you right now.` with saved roles | All picks unavailable (hub also dark). | Check channel visibility/overwrites; roles are correctly kept. |
| Rising `degraded` in `channel_routed` rows | Primaries dark, members routed to the hub fallback. | Open or re-expose the real rooms; the count is the signal. |

Delivery notes: at most two onboarding workers per shard owner; worker errors
stop the essential runner and
restart reclaims interrupted workers (at most three attempts per job).
Exhaustion fails closed until an authorized correction resets that job —
never substitute credentials or restart-loop to hide a
permissions/configuration failure.

A member can have 3 choices or menus open, and all members together 32. The bot
refuses the next one, tells the member once for each rush, and counts it in
`two_bot_gateway_choices_refused_total`. Joins and leaves have no limit: each is
a durable row, and one welcome or goodbye goes out at a time. Neither ends the
connection.

A shutdown works off accepted jobs for up to 30 seconds. It takes no new job
after 20 seconds and starts no message after 23. A message put
off this way goes back to `pending` and the attempt does not count. A failure, a
crash or a job still running when the 30 seconds end does count. The next start
goes on with a long backlog, and a ready gateway does not mean the backlog is done.

A row whose message may already have arrived is closed as `interrupted`, with
the warning `onboarding message outcome unknown; not sent again` and its job
id. Interaction callbacks are never replayed after a process restart
(`interrupted` receipt); the member re-submits from a fresh menu. A choice that
Discord gave up on before the bot could acknowledge it ends the same way, with the
warning `onboarding interaction expired before its acknowledgement; member must
reselect`. The bot applied nothing and keeps running.

If Discord does not confirm an acknowledgement at all, or the bot loses its answer, the
[send lane](discord-send-admission.md) stays held for up to a minute. That choice also
ends as `interrupted`, with the warning `onboarding interaction not answered while the
send lane is held; member must reselect`. Its member gets no message and has to choose
again. A choice that was already acknowledged waits for the lane, for up to 62 seconds,
and is then answered once. A queued welcome or goodbye waits as long. The bot keeps
running.
`completed` means worker handling ended, not that a message was sent.

`queued onboarding message not sent` (warn) names a job that was completed
without its message. Do not reset the row. Its `reason` is one of:

- `no proof that it is for the current stay`: the bot has no
  [proof](#a-message-needs-proof-of-the-stay) of the stay the member is in, Discord
  gives another join time or none, they left since, or the stay began before a
  deletion they asked for. A rejoin has a row of its own.
- `the member may be back`: Discord still finds them in the server, and does not
  give the join time of the stay that ended. The leave still ends the old stay, so a
  rejoin gets its welcome.
- `it does not say who left`: a goodbye from a version before 21 October 2026.
- `no proof of the stay that ended`: the bot has no
  [proof](#a-message-needs-proof-of-the-stay) of that stay, its record is gone, a
  later join or leave replaced it, or the stay began before a deletion that the
  member asked for.

### A message needs a recorded join

The bot sends a welcome or a goodbye only for a stay whose join it saw, and only
while that join is on record.

- Both need [proof of the stay](#a-message-needs-proof-of-the-stay). It is stored with
  the message when the message goes into the queue.
- For a welcome, Discord also has to give exactly the same join time for the member
  now. A time that is a little off, or none, does not count.
- For a goodbye, the join and the leave of that stay still have to be on record.

An erasure and an opt-out delete the record, and nothing tells the stay from an
older one afterwards. So the rest of that stay brings no message, also after the
member opts in again, accepts the rules or uses the picker. `/reopen` and the start
button work as before. The next join is a normal one.

`backfill` also writes join times, from the member list and from old logs. Those do
not count.

### A message needs proof of the stay

The bot names a member in a welcome or a goodbye only if it saw the stay so far: a
join with the time that Discord gave and every member event since. Otherwise a leave
or a rejoin may be missing, and it cannot tell the stay from an older one. Then it
sends nothing. After a completed `/privacy delete` request, the join also has to be
later than the deletion.

The proof is `members.stay_proven`. It is true from the join on, and a restart that
resumes the gateway session keeps it. The member list that Discord sends at the
start of a session proves nothing. These end the proof:

- A new gateway session. The bot begins one at each start. If the saved session is at
  most 15 minutes old, it first takes from that one what it missed. So a member who
  joined before the last restart gets no goodbye until they join again, and no welcome
  if they accept the rules only after it. The bot still records that they left.
- A gap in the sequence numbers, or Discord reporting that the server is
  unavailable.
- An opt-out. Opting in again does not bring the proof back.
- `erase-member`, for everybody in the server and not only for the erased member. A
  message that is already in the queue keeps its proof.
- A restore from an archive, or a rollback import. These also end the proof of the
  messages in the queue.
- An earlier version that ran in between.

Only a new join with a time from Discord starts a new proof. Joins from before
migration 0509 have none, so after the update only new members get a message. A
welcome that an earlier version put in the queue has none either and is not sent.
Otherwise a message in the queue keeps the proof it was queued with. It still needs
its join on record, and a goodbye its leave. So if the member joins again before it
is sent, only the message of the later stay can go out.

Do not set `members.stay_proven` or `gateway_sessions.verified_checkpoint` by hand.
A wrong value can post the name of a member whose data was deleted.

### Queued messages and `erase-member`

Follow [the erasure procedure](privacy.md#procedure). Neither the command nor the
bot checks that the gateway is paused. Keep the pause under 15 minutes. After that,
the bot does not resume its session, and what Discord held for it is lost.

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
  completed request. So in the same transaction it sets
  `gateway_sessions.verified_checkpoint` to `NULL`. The bot then no longer trusts the
  position that it saved. A restore and an import leave the same value. It does not say
  what happened, when, or to whom.
- The next start resumes the session and gets what the bot missed. It passes over each
  event that names somebody who is not on record as a member. So nothing from before
  the erasure comes back about the erased member. This ends only when the bot begins a
  new session, which it does as soon as it has caught up. A start that is cut short
  leaves the rest to the next one. If the earlier one still runs then, it can no longer
  save anything.
- A member who opted out is not on record. Their opt-out stays after an erasure, so it
  does not tell whether they were erased. Until the bot has caught up, it answers none
  of their commands and records no ban, kick or automod violation of theirs, which it
  otherwise does. If they use music and leave, it still deletes their music data.
- Discord marks the end of what the bot missed with `RESUMED`. From an older position
  it can send the one of an earlier start too. The bot begins the new session at the
  first one, so it does not learn what happened after it.
- A member on record who left in the pause is processed as usual. The bot records the
  leave, and deletes their music data and welcome receipt. They get no goodbye,
  because the erasure ended the proof of their stay.
- A member who joined in the pause is not on record, and nothing that the bot may use
  tells them from the erased member. The bot passes over their join and what they wrote
  in the pause. They get no welcome, and later no goodbye. They can open the picker
  themselves. The server is
  [still protected](#what-is-passed-over-still-counts-for-safety).
- A member on record who left and joined again in the pause stays on record as here,
  with the new join time. They get no welcome for that join.
- If the bot runs during the erasure, its next save stops it with
  `record changed from outside; checkpoint unchanged`, and it saves nothing that it
  received since. `/readyz` reports the failure for 75 seconds, then the program exits
  with code 1. The next start does the same as after a pause. Rows that do not wait
  for the saved position are not written either: levels, activity, and what
  `event_store` has about messages, threads, voice and presence. Automod violations
  and Voice Seeding also stop once they check the saved position, though what a command
  stores does not look at it, so the bot can still write that until the program exits.
  One that has never saved a position does not notice the erasure, and a version from
  before #3507 writes all of these. So stop the bot first. If one ran during an erasure,
  run `erase-member` again before the next start.
- If the pause was longer than 15 minutes, or Discord refuses to resume, the bot does
  not learn who left in it. They stay on record as here and their music data stays,
  until they join and leave again. The bot does not take a member's absence from a
  member list as a leave. Run `erase-member` for them too if they asked for it.
- An erased member who never left gets no message for that stay, whatever they do.
- A restore or a rollback import can bring the member's record back. See
  [below](#restored-databases).
- Versions before this one leave the position as it is, and save it again if they run
  during the erasure. Run the command again with this version before its gateway
  starts.
- The first start after an earlier version also passes over people who are not on
  record, because that version saved a position without `verified_checkpoint`.

### What is passed over still counts for safety

The bot checks the events that it passes over in the same way as any other, but only
in memory. It stores, logs and shows nothing about somebody who is not on record.

- Joins count for the raid alert. If one of them is not on record, the alert has only
  the number of accounts and says `Some accounts were not recorded`. It then lists no
  IDs, also not of members on record. Sort the member list by join date to see who
  joined.
- Where automod is on, it deletes messages and times out members as usual. This
  includes a message that mentions or answers somebody who is not on record. It
  stores a violation only if the author is on record. For everybody else it counts
  them until it has caught up, and then starts again from zero.
- Where containment is on, it counts bans, kicks and the other actions that it
  watches. It takes roles as usual. The alert names the executor only if they are on
  record, and it never names the target.

These are lost for the events that the bot passes over:

- The staff audit row for a ban, kick or other action. Its Discord entry ID would lead
  back to the person. Discord keeps its own audit log for 45 days.
- The join-risk flag of a new account.
- Joins, messages and voice time in statistics, levels and facts.
- After a crash, the counts in memory. An alert can then come twice. A containment
  that was under way is not taken up again.

### Restored databases

A restored database can hold members who were erased or opted out after the backup was
made. `two-bot restore` and `rollback-delta import` end the
[proof](#a-message-needs-proof-of-the-stay) of every stay and of every message in the
queue. They also set `gateway_sessions.verified_checkpoint` to `NULL`, as
`erase-member` does. So a member who came back with the backup gets no welcome or
goodbye for that stay. Their other data is back until you erase it again.

What members asked for since the backup is on record only in the database that was in
use until the restore. So restore into another database. A restore in place replaces
that evidence. Use the previous database only to read from, and only as long as you may
keep it anyway. Copy it only as a whole, to replace it. If the bot can still run on it,
do that instead of the steps below. See
[Before the bot starts on a restored database](rollback-delta.md#before-the-bot-starts-on-a-restored-database).
If you no longer have the previous database, or cannot read it,
you cannot know who was erased or opted out since. Keep the restored database offline
then, or leave the members' data out and start with an empty database.

Before the gateway starts on the restored database:

1. Stop the bot on the previous database, and let nobody write to it.
2. If the restored database lacks migrations, apply them first, whichever way it was
   restored. Use `staging-migrate`, for production with `--target production`. Without
   the migrations, `repeat-privacy` can stop with an error before it has repeated
   everything. If it did, apply them and run it again.

   Two `staging-migrate` refusals exit with status `2` and change nothing:
   - With `--target production --apply`, it refuses with
     `"production expansion requires the exact protected bundle"` whenever an
     expansion migration (`483, 484, 485, 486, 488, 489, 491, 492, 495, 496, 497,
     499, 502` cutover or `490` store) is pending unless `--expected-pending` and
     `--expected-store-pending` match that exact bundle. Databases between `0483`
     and `0499` (inclusive, such as `0499`) have only a subset pending and are
     always refused. At `0482` (with store `0478` and `web_v1` contract `1.1`),
     passing post-`0502` versions is refused by the bundle check, while passing only
     the exact bundle scopes `--apply` to `<= 502` / `<= 490` so a `--plan` from
     current `main` (which hashes post-`0502` versions too) fails
     `plan_manifest_sha256` binding; pair the protected bundle with a `--plan` from
     the expansion-scoped source at `0502`/`0490`, then run current `main` for
     versions after `0502`. `--plan` is not refused by the expansion check, and
     databases already at `0502` or later (with store `0490` applied) proceed.
     `--target staging` skips the expansion guard and runs `apply_chain` without
     `apply_expansion`'s `web_v1` contract delta (`1.3`) or
     `sql/release_schema_0502_grants.sql`; test any pre-`0502` production recovery
     on a disposable database first, and if you use `--target staging` instead of
     the protected bundle, apply and verify the reviewed roles and `web_v1`
     contract before starting the bot.
   - On a new database server, it connects with the logins in its plan and apply
     URL bindings and runs `SET ROLE two_bot_migrator_ro` (`--plan`) or
     `SET ROLE two_bot_migrator` (`--apply`), refusing with
     `"could not connect and SET ROLE ..."` until those group roles and two logins
     with those memberships exist. `--plan` also refuses if its login holds
     `two_bot_migrator` (directly, by inheritance, or as a superuser). The runbook
     names those logins `two_bot_migrator_ro_plan` and `two_bot_migrator_apply`
     (`--plan`'s `audit.memberships` readout reports `exists: false` for either
     missing name without refusing). Create the roles following
     [Database roles](database-roles.md) and the logins following
     [Runbook](runbook.md).

   After a native PostgreSQL restore (both `pg_dump` and `pg_restore` must end with
   exit 0), import an empty rollback file. Such a restore
   brings back the queue, the proofs and a position that the bot would trust. The
   import adds no rows, but it ends the proofs and the trust. Without it,
   `repeat-privacy` refuses to run. After `two-bot restore` you do not need it. Run it
   from an operator checkout, with `TWO_DATABASE_URL` set to the restored database:

   ```sh
   : > empty.ndjson
   cargo run -p two-bot-cutover --bin rollback-delta --locked -- \
     import --file empty.ndjson --apply --allow-live-target
   ```

3. See what is left to repeat. `TWO_DATABASE_URL` is the restored database, and
   `TWO_PREVIOUS_DATABASE_URL` the one before it. The command only reads the second one:

   ```sh
   two-bot repeat-privacy
   ```

   It prints five totals and `DRY RUN: no changes`, but no IDs.

   Do not use a login that belongs only to `two_bot_migrator_ro` for
   `TWO_PREVIOUS_DATABASE_URL`. Although migration `0519_gateway_starts.sql` notes its
   `SELECT` grant on `gateway_starts`, `repeat-privacy` reads `member_erasure_audit` in
   both databases (migrator-only in `sql/database_role_matrix.sql`), so a
   `two_bot_migrator_ro`-only login fails with `database error (details redacted)`. With
   `--execute`, it also reads `retention_purge_checks` in the previous database
   (`runtime_only`, withheld from `two_bot_migrator_ro`) when replacing an earlier queued
   purge for a server that left, returned, and left again. Use a separate reviewed
   read-only login for `TWO_PREVIOUS_DATABASE_URL` that can read every table and write
   none (the same read-only login can cover `rollback-delta compare` in step 7 if it can
   also read sequences in `public`). For `TWO_DATABASE_URL`, use a separate reviewed
   operator login that can read `member_erasure_audit` and, for `--execute`, perform the
   command's writes. See [Database roles](database-roles.md).
4. Set `TWO_ERASURE_ACTOR` to a nonblank name of at most 120 UTF-8 bytes with no
   control characters. `repeat-privacy` adds the eight-byte prefix `restore:`
   before storing the name. Then run the command below.

   ```sh
   two-bot repeat-privacy --execute
   ```

   Go on only if it ends with `REPEATED AND VERIFIED` and exit code 0.
5. Repeat the operator erasures by hand with
   [`erase-member`](privacy.md#procedure). `operator erasures to repeat by hand` is how
   many of them the restored database does not have. Their receipts do not name the
   members, so take them from the requests. If you cannot name each one, keep the
   database offline.
6. Check that the queue has no open rows if you also go back to an older version. See
   [Rollback](#rollback).
7. Compare the two databases, with the same variables as in step 3:

   ```sh
   rollback-delta compare > differences.txt
   ```

   Go on only with exit code 0. On any other code keep the bot off, repair nothing by
   hand, and do what
   [Before the bot starts on a restored database](rollback-delta.md#before-the-bot-starts-on-a-restored-database)
   says.

Then copy the current leaderboard choices from the previous database, as step 2 of
[Reconcile and reopen](runbook.md#reconcile-and-reopen) says, and start the gateway only
at its step 3. The copy comes after every step above and the rollback import below,
because an erasure deletes the member's hides. An erasure run after the copy would
remove a hide that a member saved after their deletion request. After the copy, do not run
`repeat-privacy` again or repeat an erasure from before the restore. `repeat-privacy`
also takes the choices in the previous database for the latest, and refuses and changes
nothing once the gateway has run on the restored database, also after an erasure or a
cleared session. Do not import an empty file to get past that. If the gateway started
before you repeated everything, stop it, restore the backup into another database and
begin again at step 1. That loses what was stored since the start, also later choices.
If `repeat-privacy` ran again after the copy anyway, keep the boards closed and do
that step 2 again.

`repeat-privacy` does this:

- It repeats the opt-out purge of each member who has a later receipt in
  `privacy_opt_out_audit` of the previous database, also if they opted in again since.
- It also repeats the purge if a member is opted out and the restored database still
  has rows about them. Do not add a row to `privacy_opt_outs` by hand. The bot takes
  such a member for opted out already and deletes nothing.
- It then leaves the member opted out or opted in, as in the previous database. There is
  one exception. If somebody asked for an opt-out again on the restored database, and the
  previous one shows an opt-in, the opt-out stays. The command counts it as `opt-outs that
  stay although the previous database does not have them`. It also counts an opt-out there
  that was asked for again right before the backup, because the two look the same. If the
  member wants to be in, they use `/privacy opt-in` once the bot runs.
- An opt-out from before XP, streaks, badges, Sparks and lobby cards joined the purge
  [keeps those rows](privacy.md#member-opt-out-per-user-per-guild), and so does the
  command while the member stays opted out. If they opted in again since, it deletes
  them, because no record says which kind of opt-out it was.
- It erases each member whose `/privacy delete` request came after the backup, or was
  completed after it. A request that was open then and is still open stays with the
  bot. A waiting role reaction that was never claimed and has no recorded effects is
  erased with the member; any claimed, initialized, or unsettled role reaction still
  stops the erasure.
- It repeats queued server purges. It also queues a purge if the previous database
  lost all rows for the server, or lost its last member and event rows. A capture or
  erasure fence can arrive after a purge. When the same tables remain and only these
  rows suggest a departure, the command compares them. An unchanged copy adds no purge.
  It queues servers before repeating member choices. If that fails, it leaves those
  choices alone. A repeated choice can be the first row about a server. If the command
  cannot queue it then, it fails and the next run queues it. The bot purges a
  server only while Discord says that the bot is out of it, and drops the purge once
  Discord names the server in a new session. So a server that is counted because all its
  members opted out loses nothing else.
- If the bot came back to a server after the backup and left it again, the purge gets the
  deadline of the later removal.
- It cannot see that the bot left a server in two cases: if the backup has no members, no
  events and no captures (`event_store`) of that server and the previous database has
  other rows of it, and if the bot came back since. The rows from before are then in the
  restored database again. If you know of such a server, do not start the gateway on the
  restored database, and do not delete single rows by hand. If the bot can still run on
  the previous database, start it there again.
- It checks everything again at the end. If something is left, it fails with the
  number. An unsettled moderation action can cause that, as for `erase-member`. Settle
  it and run the command again. A second run repeats only what is left.
- It refuses to run if both URLs name one database, or if the restored database has
  later opt-outs than the previous one.
- It also refuses if the restored database shows a gateway start that was not reset
  since the restore, or one that is later than the previous database. Session clearing
  (such as Discord close 4007 or 4009) and member erasure leave that marker in place.
- It also refuses if a member opted in on the restored database after an opt-out that
  both databases have on record, whatever the gateway state says.

If a member asks for an opt-out before the bot is back, store it on the previous database
with [`privacy-opt-out --execute`](runbook.md#opt-out-requests) of this version, also if
the member is opted out already, and make the copy after that. If you already have the
copy, or can only read the previous database, store it right after the bot has started on
the restored one. Step 7 allows no change before that.

For a rollback to a database from before a cutover, follow the
[order of a rollback](rollback-delta.md#order-of-a-rollback). The
last export has every receipt, and `rollback-delta import` itself repeats the opt-outs,
the requested deletions and the operator erasures that came after the backup. So steps 2
to 5 are not needed. Skip them. Step 4 before the import can even keep a member out who
is in again: one who had repeated their opt-out right before the backup, and opted in, out
and in again after it. Step 5, before or after the import, would also delete what a member
who came back has stored since. After the import, step 3 shows if all of it is repeated: no
opt-outs, no requested deletions and no operator erasures. The import does not know which
server purges the previous database has finished. So if step 3 shows servers to purge, run
step 4 after the import. With no opt-outs, no opt-ins and no requested deletions left, it
only queues these purges. If step 3 refuses with `the restored database knows of later
changes than the previous one`, somebody stored an opt-out on the restored database, or the
URLs are swapped. Steps 6 and 7 stay. If the previous database was in use since the backup,
expect that such a database does not pass step 7.

Exit 0 or 3 from `rollback-delta import --apply` means the import committed. Exit 3
means some rows were omitted. Review the [divergent rows](rollback-delta.md#what-an-import-changes)
without editing them by hand. Start the bot on the restored database only if
`rollback-delta compare` in step 7 exits with code 0.

At startup, the bot can resume only if the saved session’s last refresh
(`gateway_sessions.updated_at`) is at most 15 minutes old and Discord accepts the
resume. Heartbeats can refresh that timestamp without advancing the saved sequence.
Even a new backup can contain a stale session.
On resume, the bot processes departures Discord replays after the saved sequence
up to the first `RESUMED`. If the bot restarted between the backup and the restore,
that first `RESUMED` marks the earlier restart. The bot misses departures after
that point. Without a resume, it misses all departures since the backup.

### Rollback

A rollback is unsafe while the queue has open rows. Older versions make none of
these checks:

- They send a queued welcome into a later stay, a goodbye to a member who is back
  and a goodbye that does not say who left.
- They send a message for a member whose record is absent, also after an erasure.
- They send a welcome or a goodbye without proof of the stay.
- They send an uncertain message again, and record no marker for it.
- Their erasures leave the member's queue rows in place, and leave the saved position
  trusted.
- They do not check whether the position is trusted. They take back an erased member
  from what Discord still holds, and may send them a welcome or a goodbye.
- They end the [proof](#a-message-needs-proof-of-the-stay) of every stay. After you
  return to this version, only members who join from then on get a message.

Let this version empty the queue before you roll back. After an erasure, a restore or
an import, also let it start once and catch up, until this returns 0:

```sql
SELECT count(*) FROM gateway_sessions
WHERE verified_checkpoint IS NULL OR verified_checkpoint LIKE '% replay %';
```

If it cannot empty the queue, check for `running` rows whose payload starts with
`{"interrupted_interaction":"send"`. A version that does not write the
`onboarding message outcome unknown; not sent again` warning sends such a message
again. On the third attempt it marks the row `failed` and stops, and so does every
later start. The message may already have arrived, so the authorized correction sets
the row to `interrupted` and its payload to `NULL`, never back to `pending`.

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
