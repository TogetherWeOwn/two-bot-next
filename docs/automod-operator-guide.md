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

`AutomodEffect` (`crates/core/src/automod_runtime.rs`) is the only
vocabulary automod acts in:

- `DeleteMessage` — delete the exact matched message, always first.
- `WarnMember` — the counted ledger row **is** the warning; Discord gets no
  call (`enforce` in `crates/discord/src/automod_activation.rs`).
- `TimeoutMember { seconds }` — follows a *confirmed* delete; default 600 s.

The rung comes from `sanction_for`
(`crates/core/src/automod.rs:136`): the highest rung whose threshold is at
or below the violation count (count clamped to ≥ 1). The default ladder
(`crates/core/src/automod.rs:114`) is 1 → delete, 2 → warn, 3 → timeout
600 s; `TWO_AUTOMOD_SANCTIONS` replaces it (must start at violation 1,
unique integer thresholds 1–100).

`PlanOutcome` (`crates/core/src/automod_runtime.rs`) tells you why a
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
- Automod remembers only the last messages of each member, as many as the repeat
  count. After you [raise the count](#raising-the-repeat-count), a running bot may
  need a few new copies before it finds a repeat again.

If repeats seem under-counted after a restart or traffic spike, suspect a
swept tracker plus a preserved-decision replay (same-revision retries judge the
stored earlier copies by the current settings instead of re-running the tracker),
not a lost message.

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
(`crates/discord/src/automod_activation.rs`): `Bypassed`, `Duplicate`,
`Unavailable`, `Waiting`, `Completed` (typed receipt; `deleted` is a confirmed
REST result, never an intention) or `Retained`. A `Retained` claim waits for
recorded reconciliation; nothing that Discord may have seen is sent again.

### The look at a message before its delete

An event can be old when automod gets it. Discord sends events again after a
restart, and a delivery can wait behind others. So automod judges every match by
what the message is now:

1. It takes over the live settings.
2. It reads the bot's own roles, then the server, then the author.
3. It waits for the send lane, and then keeps it until step 6 is done. A protected
   author's message is not deleted, so there it keeps the lane only for step 4. If it
   has waited for more than 0.75 s since it read the server, it reads the server and the
   author again now, before step 4.
4. It reads the message.
5. It takes over the live settings again. If the message is gone, could not be
   read or breaks no rule now, nothing is deleted or counted. A switch to dry-run
   stops the delete too.
6. It claims the match, counts the violation and sends the delete.

If the message is gone or breaks no rule now, the match is settled as `Accepted`,
and no later start looks at it again. If the message could not be read, it stays up.

A repeated message is judged by the repeat settings of that moment and by how long
before it the earlier copies came, which the claim store keeps with the match. The
match knows [only some of the earlier copies](#raising-the-repeat-count). After an
edit, only the copies that this process has seen count.

Step 4 needs `Read Message History` in the channel. Without it, automod deletes and
counts nothing there, and `automod_facts_read_failed` shows step `message` with cause
`rejected`. See [how to find such a channel](#channels-where-the-bot-cannot-read-messages).
After another failed read, the match gets
[a later look](#deliveries-that-wait-for-a-later-look).

A change between step 4 and the delete is still missed. That gap is only as long as
the claim store needs, because automod does not wait for the lane in it.

A role or an owner that changes after the last read of the server, or an author's new role
after the last read of the author, does not count for this message any more. Between the
last read of the server and the delete, automod reads the author and the message. How long
it can also wait there depends on step 3:

- **It did not read the server and the author again.** All waits together are at most
  0.75 s: for a call that has the lane, for a lookup about the bot's servers, which can
  take 5 s, and for a rate limit.
- **It read them again.** Then it has the lane, so no other call holds it up. But the
  second read of the author can wait up to 1 s for a rate limit, which is not part of the
  0.75 s.

So such a change can be missed for up to about 1.5 s if Discord answers in 150 ms, and for
about 5 s if it answers in 2 s. It can be about 2.6 s and 8 s if one of the bot's own roles
was just deleted. Automod then reads the bot's roles again before the author, and that read
can wait 1 s for a rate limit too. A slow database adds its own time.

If a second read fails or needs a rate limit pause of more than 1 s, nothing is deleted or
counted. The match then waits for [a later look](#deliveries-that-wait-for-a-later-look),
which starts with fresh reads.

Steps 4 and 6 use the lane one after the other, so other calls find it busy for up to two
calls, or up to four if automod reads the server and the author again. It is five if it
also reads the bot's roles again. The bot answers a command only if it gets the lane
within 2.5 s. If Discord and the claim store together need longer than that, a command that
arrives at the start stays without an answer.

### Raising the repeat count

A match knows a limited number of earlier copies. Automod remembers only the last
messages of each member, as many as `TWO_AUTOMOD_REPEAT_COUNT` says. With a match it
keeps how long before it the copies among them came, if they were inside the window.
That is at most 20 numbers, because the count is at most 20.

If you raise the count while a repeated message waits, the match may know too few
copies for the new count, even if the channel has enough. Automod then leaves the
message up and does not count it, unless it breaks another rule. For example:

1. The count is 3, and a member sends the same text six times. The sixth message waits.
2. You raise the count to 5.
3. The match knows three earlier copies. With the sixth message that makes four, so
   automod does not see a repeat any more.

The same happens if the bot restarts during the wait. Raising the count by 1 can be
enough, for example if the member sent something else in between. Lowering the count,
or changing only the window, does not have this effect.

The match is settled as `Accepted`, like a message that breaks no rule. No later start
looks at it again, and setting the count back does not change that. No log line names
the message, and `two_bot_automod_decisions_total` counts it with the clean ones.

What to do:

- Raise the count when no raid is running, if you can wait.
- If you raised it during a raid, look through the channels for copies that are still
  up. Remove by hand the ones that you do not want to keep.

### Deliveries that wait for the send lane

`Waiting` means another Discord call held the shared send lane. The gateway
worker goes on with the next event, and one background task finishes the waiting
deliveries in order. At most 64 can wait. Each stays uncounted until the task
holds the lane for its delete. Once other calls have kept the lane busy for 2.5 s
without a break since a delivery came, the task goes on with the next one. The match
then waits for [a later look](#deliveries-that-wait-for-a-later-look).

If a match finds the queue full, the gateway worker waits for room, for up to 10 s,
but only until another event comes. Then the match waits for a later look. The worker
also goes on at once when other calls have kept the lane busy for 2.5 s without a
break, or while reads fail.

Every edit, and a message that came without member data, has no stored match before
the bot has read it, and a crash would lose it. So the gateway worker reads it itself,
also while others wait in the queue, and every event behind it waits for that. If the
worker does not get the lane, the delivery joins the queue and goes before all stored
matches. That can be a few milliseconds after the event, because the worker asks for a
busy lane only once. If the bot then stops or crashes before the task has read the message,
the message stays up, unless Discord sends the event again. The delivery stays in the queue
until the task gets the lane, also when a call that a crash cut off keeps the lane busy for
a minute. If the queue is full, the newest stored match makes room for it and waits for a
later look.

A lookup about the bot's servers can have the lane for up to 5 s. The task then
waits for its turn, as
[other calls do](discord-send-admission.md#transportbootstrap-handoff), and that
time is not part of the 2.5 s. If the lookup gets the lane before one of the
gateway worker's own reads, that read and every event behind it wait.

While no delivery waits, the gateway worker makes all calls for a match itself, usually
five. When another event comes meanwhile, or after 1.5 s, the worker ends the call that it
is in and leaves the match to the background task, which starts again with the first
call. Only the [last look and the delete](#the-look-at-a-message-before-its-delete) stay
together.

So a raid does not hold up the gateway worker, but its deletes can come late, because the
task handles one message after the other. For each match it reads the server's roles, the
author and the message again. So a role that becomes a staff role while matches wait
protects its members from the next match on. While more matches wait, the task reads the
bot's own roles only once every 2 s. They decide about warnings and timeouts, never about
a delete. When Discord answers in 150 ms, the task deletes about 1.4 messages a second.
In test raids of 1.5 bad messages a second for two minutes, the last delete came 4 to 23 s
after the last message. It comes later when the bot's machine is short of CPU time.

Deletes also come late when Discord is slow and many members use `/help`, because the
commands and automod share the lane. Each new bad message then waits longer than the one
before, until the load ends. After that the task catches up. In load tests, a simulated
Discord needed 2 s for each answer, a bad message came every 10 s, and members sent about
two commands a second. When that lasted 100 s, half of the bad messages were still up after
45 s. When it lasted 300 s, half were still up after 108 s. Each one was deleted and counted
once in the end, and automod logged no warning about the delay. So if bad messages stay up
that long, first check how fast Discord answers.

A message that names somebody who is
[not on record](onboarding-operator-guide.md#what-is-passed-over-still-counts-for-safety)
after an erasure or a restore never joins the queue or the claim store. The gateway worker
handles it itself and waits up to 2.5 s for a busy lane.

A lookup, a very slow answer or many edits can still hold up the gateway worker. If more
than 64 events wait behind it, the bot
[stops reading](runbook.md#restart-semantics-durable-resume-not-full-state-recovery)
until the worker has taken the next one. Matches in the queue go on in that time.

The task finds out about an edit or a deletion only when it
[looks at the message](#the-look-at-a-message-before-its-delete). Discord's event
about an edit joins the queue behind the message, and events about deletions do
not reach automod.

### Deliveries that wait for a later look

The claim store keeps a match from the moment that automod finds it. So the task can
look at it again without a restart. It does that after a failed read, a lane that
stayed busy for 2.5 s, or a full queue. Each look runs the
[six steps](#the-look-at-a-message-before-its-delete) again, so it deletes nothing that
was cleaned up in the meantime, and counts nothing twice.

- **Order.** New deliveries go first, the oldest of them at the front.
- **Lane still busy.** The task asks for the lane every 20 ms for up to 2.5 s, pauses
  for 250 ms and starts again. A new delivery ends this at once and goes first.
- **Failed read.** Timeouts, 5xx answers, rate limits and executor guards count as
  failed. Automod then tries nothing for 1 s, also no new message. After that it looks
  at one match. If the read fails again, the next rest is twice as long, and at least
  four times as long as that look took, but at most 30 s. The first look that works
  ends the rest for all matches. So the bot has the lane for other calls while Discord
  is slow, however many bad messages come. Discord's rate limits and the
  [invalid-request breaker](runbook.md#alert-rest-breaker-opens) apply to each read
  as before.
- **End.** After a failed look the task gives up on every match that it has had for 15
  minutes. It logs `automod gave up on unsettled matches` with their number.
- **At most 3,000 matches.** The message of any further one stays up.

Some messages get no later look:

- Discord refused the read, for example with a 403. Only
  [the next start](#what-a-restart-does-with-stored-matches) tries again.
- The read of an edit, or of a message that came without member data, failed.
- The claim store failed.

### Channels where the bot cannot read messages

The bot needs `Read Message History` in the channel, and in the chat of a voice
channel also `Connect`. Without them, automod deletes and counts nothing there, even
if the bot has `Manage Messages`.

Automod cannot do better without these permissions. An event can be old, and the bot
cannot tell. If the author has edited the message since, Discord's event about the
edit can still be on its way. Until it comes, the bot sees the same as for a message
that nobody changed: one event with a bad text, and a refused read. So any rule that
deletes the unchanged message also deletes the edited one. A free send lane or an
event that was never saved does not change that. Each other Discord call that shows
the message needs the same permission, or it changes or publishes the message.

To find these channels:

1. Before the rollout, run [`two-bot preflight`](preflight.md) with the environment
   of the deployment. Each `FAIL` line `automod channel <id>` names a channel where
   the bot can delete messages but automod cannot read them, and the permission that
   it needs.
2. Give the bot's role that permission in the channel. If automod should not work
   there, put the channel in `TWO_AUTOMOD_EXEMPT_CHANNEL_IDS` instead.
3. Run the preflight again, until no such line is left. In a text channel,
   `/mod-preflight` shows the same permissions for that channel.
4. After the rollout, look for the warning `automod_channel_unreadable`. Its field
   `channel_id` names the channel or thread. It comes with the first bad message
   there, and then at most once an hour. It is the only sign if somebody changes the
   permissions later.

After you give the permission, new messages are handled at once. Automod looks at
earlier ones again only at [the next start](#what-a-restart-does-with-stored-matches),
if they are less than 15 minutes old. Check the others by hand.

### What a stop does to waiting deliveries

How much time the waiting deliveries get depends on the stop:

- **Clean stop.** The task goes on for up to 12 s after the last event. The
  [shutdown limit](configuration.md#shutdown) includes this time.
- **Error stop.** `dispatch I/O deadline exceeded` and
  `dispatch drain deadline exceeded` are two examples. The task goes on for the 75 s in which
  [`/readyz` reports the failure](startup-diagnostics.md). A shutdown signal ends
  this time at once.
- **Crash.** The task ends at once, without a warning.

Later looks go on in the same time, after the waiting deliveries. If a rest would end
after that time, the task stops at once.

At a clean stop or an error stop, a delivery that is past step 5 gets up to 10 s
to finish. If it needs longer, the bot stops without a warning about it. The
messages of all others stay up, uncounted. One warning,
`automod stopped with waiting deliveries`, says how many there are. It counts the
matches that wait for a later look too, and those that this start found in the claim
store but had not looked at yet.

Nothing joins the queue after that. If the gateway worker gets an event that
would have to wait, it keeps the event for up to 12 s and does not save its
position. If the bot ends within that time, Discord sends the event again.

### What a restart does with stored matches

A resumed session does not bring those messages back. The gateway worker saves its
position after it has put a match in the queue, and Discord sends only what comes
after that position. So the bot looks for them itself. The claim store keeps every
match that waits, and each start reads the matches of the last 15 minutes that
nothing was counted or sent for. It takes at most 3,000, the oldest first. The bot
could not get through more before the rest are 15 minutes old.

- The task starts on them once the bot has read the live settings, normally within
  15 s. If the settings cannot be read, it leaves the messages up.
- It judges each one with the
  [six steps](#the-look-at-a-message-before-its-delete). So a message that was edited
  clean or removed in the meantime is not counted. In dry-run the task leaves the
  matches for a later start.
- New deliveries go first, and each has its own 2.5 s for the lane.
- After a busy lane or a failed read, the match gets
  [a later look](#deliveries-that-wait-for-a-later-look). A bot that crashed during a
  call can keep the lane busy for up to a minute.

This includes the matches that waited for a later look when the bot stopped, and those
that Discord did not let the bot read.

Some messages do not come back this way:

- An edit, or a message that came without member data, was still in the queue because
  the gateway worker had not got the lane to read it. The warning about the stop counts
  these in `waiting` but not in `stored`.
- A match is older than 15 minutes, or it is not among the oldest 3,000.
- The author has left the server, so automod cannot read their roles.
- A repeated message was stored by a build from before migration `0521`, which kept
  nothing about the earlier copies.

If Discord does send one of these messages again, automod handles it then. However
often a message comes back, it is counted once.

If Discord replays an unfinished delivery, [claims after a crash](#claims-after-a-crash)
explains when a new worker can take it over.

### Signals

Failed strict Discord facts reads have the sampled `automod_facts_read_failed`
warning below as their `Unavailable` signal. A 404 or incomplete snapshot stays
silent, so not every unavailable result has a matching warning.

| Signal | Meaning | Triage |
| --- | --- | --- |
| `automod_config_invalid` (`gateway_failure`) | Boot rejected the automod environment | Check `TWO_AUTOMOD_*` values and `TWO_OWEN_USER_ID`; fix config, restart. Never bypass the gate. |
| `automod_executor_failed` (`gateway_failure`) | REST executor failed to build | Check executor/token/network configuration; no Discord mutation was attempted. |
| Boot warning `TWO_AUTOMOD_ENFORCE is set to a value other than 0 or 1` | Deployment value is neither `0` nor `1`; dry-run in effect | Set the deployment value to exactly `0` or `1`. The "automod activation wired" line (`crates/bot/src/main.rs`) reports the boot-resolved `mode` (`dry_run`/`enforce`). |
| WARN `automod_facts_read_failed` with fixed `step` and `cause` | A strict facts read failed; automod keeps the existing `Unavailable`/fail-closed behavior. `step` is `guild`, `bot_member`, `target_member` (also enrichment's author membership) or `message`. First failure then at most one line per 60 s per resolver across all steps/guilds; not a per-delivery count. | For `rejected`, check bot permissions/access; for `rate_limited`, inspect Discord limits; for `unavailable`/`timeout`, inspect upstream/network health; for guard causes, inspect shared executor guard state; for `admission_blocked`, the send lane stayed busy for 2.5 s, so see [send admission blocked](runbook.md#alert-send-admission-blocked). Except after `rejected`, automod [looks again later](#deliveries-that-wait-for-a-later-look) by itself. Do not send the action by hand or go live because of this signal. See the [event catalog](observability-event-catalog.md#automod-facts-read-warnings) for fields and sampling limits. |
| WARN `automod_channel_unreadable` with `channel_id` | Discord refused to let the bot read a bad message in this channel or thread. At most once an hour for each channel, and for at most 100 channels an hour. | The message is still up. Mostly the bot lacks [a permission there](#channels-where-the-bot-cannot-read-messages), and then automod deletes nothing in the channel until you give it or exempt the channel. If the permissions are in place, Discord refused the read for another reason, such as an invalid bot token. |
| WARN `automod gave up on unsettled matches` | Reads were still failing 15 minutes after these matches came, or after the bot started. `matches` is their number. | Treat the messages as still up. Check Discord's health and the `cause` in `automod_facts_read_failed`. |
| WARN `automod has too many unsettled matches` | 3,000 matches already wait for a later look, so this one gets none | Same as above. The next start looks at it if it comes within 15 minutes. |
| WARN `automod waiting queue full` | An edit, or a message without member data, got no room in the queue. Either 64 others like it waited there, or 3,000 matches already waited for a later look. | Automod does not check it again. Treat the message as still up. Check how fast Discord and the claim store answer, and [what holds the lane](runbook.md#alert-send-admission-blocked). |
| WARN `automod gave up on a delivery that it may not store: send lane busy` | Other calls kept the lane busy for 2.5 s while the bot checked a message that names somebody who is not on record | The message stays up, and automod does not look at it again. If this warning keeps coming, check [what holds the lane](runbook.md#alert-send-admission-blocked). |
| WARN `automod delete not sent: send lane busy` | Other calls kept the lane busy for 2.5 s right before a delete | The match gets [a later look](#deliveries-that-wait-for-a-later-look). If this warning keeps coming, check [what holds the lane](runbook.md#alert-send-admission-blocked). |
| WARN `automod delete not sent; counted message left up` with `message_id` and `cause` | The violation was counted, but the bot stopped its own delete before Discord got it. With `guard_admission_timeout`, the claim store took too long, so the bot gave the lane back after 30 s, or the lane store took too long. With `unavailable`, the lane store failed. Other `guard_` causes are the executor guard. The outcome is `SanctionRefused` with `deleted: false`. | The message is still up, and automod does not try it again, not even after a restart. Remove it by hand if needed. Check DB health, or the executor guard for its causes. |
| WARN `automod stopped with waiting deliveries` | The bot stopped before the task had finished all deliveries. The field `waiting` is the number of unfinished deliveries, with those that wait for a later look. It includes the one that the task was handling, if the stop ended it before its delete. `stored` is how many of them have a stored match. | [The next start](#what-a-restart-does-with-stored-matches) looks at the `stored` ones again if it comes within 15 minutes. Treat the others as still up. The task had not finished checking them, so automod might have left some of them up anyway. |
| INFO `automod looks at stored matches again` | A start found `matches` stored matches that an earlier process had not finished | None. The outcomes are in `two_bot_automod_decisions_total`. |
| WARN `automod stored matches unavailable` or `automod stored matches timed out` | The claim store failed when a start looked for stored matches | Check DB health. The next start looks again if it comes within 15 minutes. |
| WARN `automod waiting delivery stuck` | The task gave up on a delivery after 120 s because the claim store hung | The message may be up or gone. Inspect the claim ledger and DB health. |
| `Retained(UncertainDelete)` | Delete response uncertain; no follow-up sanction sent | Recorded reconciliation case. Do not resend the sanction by hand; reconcile through the claim ledger. |
| `Retained(UncertainTimeout)` | Delete confirmed, timeout uncertain | Same as above; the delete happened, the timeout is unknown. |
| `Retained(Ledger)`, `Retained(CompletionRefused)` | Store write failed after possible counting | Inspect the claim ledger and DB health; duplicate suppression favors no repeated sanctions. |
| `Retained(RecheckUnavailable)` | A recovered claim's message or author could not be read again | Nothing was sent. Another delivery of the message tries again; without one the message stays up. Check read access to the channel and the `automod_facts_read_failed` signal. |
| `Retained(FenceRefused)`, `Retained(PreserveRefused)`, `Retained(PlanUnavailable)` | Mutation fence, pre-count preservation or planning refused | Nothing was sent. Check store role grants (migrations `0220`–`0223` matrix) and the plan outcome; fail-closed is intended. |
| WARN `automod claim unavailable` with `error` | The claim store failed when automod claimed a message, either at its first look or after the wait for the send lane. As in all automod warnings about this store, `error` gives only the kind of failure: `connection`, `pool_timeout`, `pool_closed`, `invalid_argument`, `other`, or `database` with the SQLSTATE. | This attempt deleted and counted nothing. If the match was stored before the failure, [the next start](#what-a-restart-does-with-stored-matches) tries again. Otherwise automod does not repeat it. Check DB health. Treat a message that broke a rule as still up. |
| `Completed` with `SanctionRefused`, `deleted: true` | Warn/timeout refused: bot role too low or missing `MODERATE_MEMBERS` | Raise the bot's role above the target and grant moderation permission; the delete succeeded. |
| `Completed` with `SanctionRefused`, `deleted: false` | Delete rejected before mutation (permission, guard paused/circuit open), or not sent at all; no ladder step | The message was not deleted. If `automod delete not sent; counted message left up` names it, start there. Otherwise check `MANAGE_MESSAGES` in the channel. |
| Expected message untouched, outcome `Bypassed` | Outside the fence (wrong guild, DM, unapproved identity) | Verify the staging guild scope and activation approval; flags alone never widen scope. |
| Expected message untouched, `Completed` with `Accepted`, `matched: true` | The message broke a rule when it came. When automod read it, it was gone, or automod found no broken rule. | None, if someone cleaned it up or the settings now allow it. If the repeat count went up, [check the message yourself](#raising-the-repeat-count). |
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
