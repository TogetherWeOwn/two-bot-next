# Event store (P1 wiring note)

Engineering note for the gateway capture table (`event_store`).
Read the status line first: the capture slices land incrementally, and each
landing slice registers its columns across the migration lock, the database
role matrix, the backup inventory, the member-erasure plan and the docs.
Until a slice's registration lands, this note describes the wired end-state
each slice must reach. See [privacy.md](privacy.md) and the
[operations runbook](runbook.md#event-store-capture-gaps-and-lag).

## Privacy fence: ids, timestamps and enums only

Every slice stores identity plus timestamps (`event_type`, `guild_id`,
`user_id`, `event_time`, `received_at`, `dedup_key`) and small enum, flag or
id-reference columns. Message bodies and custom free text are never stored:
each slice's acceptance suite carries a tripwire with sentinel strings that
must appear in no stored row.

| Slice | Stored besides identity + timestamps | Never stored |
| --- | --- | --- |
| Message create | Message/channel/guild/author ids only (`message_id` plus the shared identity columns) | Content/body, embeds, attachments, username, custom-status text |
| Member add/remove/update | Membership deltas only: `premium_since`, `nick_changed` flag, role-id list | Bio, about, username, nickname |
| Presence | Status and activity-TYPE enums plus application id | Custom-status text; activity name, details, state, URL, emoji |
| Voice state/server | Channel/session ids plus mute, deaf, self-mute, self-deaf, self-video, self-stream and suppress flags | Audio, transcripts, voice tokens, endpoints |
| Message update/delete + reactions | Channel/message IDs for updates and deletes, plus `message_edited` and `message_edited_at` for edits. Live reactions keep channel and reactor IDs. | Content, embeds, attachments, username |
| Thread lifecycle + member deltas | Thread/parent ids plus archived, locked and invitable flags | Thread name, topic, message body, username |
| Invite + scheduled-event | Invite-code hash and entity-type enums | Raw invite code (in no column, including `dedup_key`), description, name, location, username |
| Role and channel permission snapshots | Validated decimal permission masks, resource IDs and overwrite subjects | Role names, nicknames, channel topics |
| Stage + interaction-observe + audit-log | Privacy-level, interaction-type and action-type enums | Topic, bearer token, change detail, options, reason |

Interaction capture is observe-only: the bearer token stays in the live
dispatch for the acknowledgement path and is never stored.

Live captures are off by default. The configured guild's writer needs
both `TWO_EVENT_STORE_CAPTURE=1` and `TWO_RETENTION_MODE=execute`. It also
honors the guild activity switch and individual analytics opt-outs. On a
member update, `roles` holds sorted `added` and `removed` role-ID arrays.
An empty legacy-style array signals a missing cache baseline. `premium_since`
is the current boost's Discord start timestamp, so count distinct start
timestamps per member rather than counting member-update rows as boosts.

Invite creates and deletes keep a SHA-256 code hash and inviter ID for known,
non-suppressed inviters. Deletes use the existing guild and channel invite
baseline. Unknown and opted-out attribution leaves both fields blank. Live audit
entries are a safety exception: they ignore the activity switch and opt-outs.
[Audit snapshots](#audit-snapshots) are not. Invite creates and audit entries use
their Discord creation time. Other dispatches use receipt time.

Resume-safe redelivery is first-wins: every insert runs
`ON CONFLICT (dedup_key) DO NOTHING` against the single shared unique index
on `dedup_key`, so a gateway resume redelivery inserts nothing. This live writer
keys deliveries by guild, hashed session ID and sequence, and keys audit entries
by guild and entry ID. Later slices
add columns with `ADD COLUMN IF NOT EXISTS` and reuse that index rather than
adding a second unique constraint.

Discord can also send an event again under a new sequence, or to a second
connection. Those have a different delivery key, so the key also ends in two short
hashes: what the event is about, and what it says. No text from a message is in them,
and neither are inviters. The hash of a message edit covers only the edit time in
microseconds, whether the message is pinned, its flags and its number of embeds. The
hash of a new poll covers only the IDs of the message and its author, and that of an
AutoMod action only its IDs and action type. For other compared events, the writer hashes
the original dispatch payload before the Discord library can discard unfamiliar fields.
For a thread membership batch, it hashes each added member's full entry or each removed
member's ID separately. Changes to a neighbor in the batch do not affect that hash.
The order of the JSON
fields makes no difference. The hashes are deleted with the row. An invite whose inviter
is unknown or opted out gets no hashes, because one would be made from its code.

Before an insert, the writer looks at the events about the same thing. An event equal to
the one right before it, within 300 seconds, is the same event and is not stored again.
A real second time has something different in between: a member who is banned twice
was unbanned first.

That is only true if nothing in between is missing. So an event that can happen twice,
such as a ban, a reaction or a leave, repeats only an event that the running bot got in
the same session and saved, with no break since. A break is a restart, a new session,
a hole in the sequence, an outage of the server, a full queue, a failed save, or an event
that the bot passes over because it catches up after an erasure or a restore. After a
break the event counts again, because the bot may have missed the unban. A copy then
counts again too, and so does the copy that a second connection gets. An event with an
ID or time of its own, such as a new channel, a deletion or an edit, is known after a
break and from another connection as well. Nothing is compared with rows from before
the last change of the server's analytics settings.

A role or guild change or a bot member update can hide an unban, a reaction removal
or a withdrawn vote. These events restart the comparison for bans, reactions and
poll votes. Channel updates also restart reaction and vote comparisons across the
guild because a category can affect other channels. This can let a late copy through
even if access stayed the same. A thread update restarts the comparison for that
thread’s membership updates because reopening it can repeat the original join time.

Reaction clears are stored with the gateway commit, which can be later than the
reactions around them. So the reaction writer notes a clear when it arrives, and a
reaction on that message counts again after it.

For some kinds a repeat and a real second event look the same with nothing recorded in
between. They count for each delivery, so a real one is never lost:
webhook and integration list changes, pin changes, voice effects, thread list
syncs, server snapshots, removals of the bot from the server, automod actions without a
message ID, message updates without an edit time or an author, invites without hashes,
and reaction clears. A server snapshot lies between two removals, but a restart records
one too, so it cannot tell them apart.

Discord sends the old edit time again when something else about a message changes. So
two updates in a row count as one if they have the same edit time, pinned state, flags
and number of embeds, as when only the text of a link preview changed.

Live voice and presence capture requires `TWO_VOICE_PRESENCE_CAPTURE=1` and
`TWO_RETENTION_MODE=execute`.
Presence also needs `TWO_VOICE=1` and `TWO_VOICE_PRESENCE=1`. The guild-scoped writer
deduplicates as described above, queuing 2,048 rows and writing 256 per five seconds.

Capture also covers `room_created`, `room_renamed`, `room_deleted` and `room_peak`.
Peaks count up to 256 occupants. A larger room stores no peak row, and `/readyz` stops reporting
`statbot_capture_active` until the next restart. Opt-out removes rows attributed to the
creator or joiner. Other members' past counts remain anonymous. Room names and
occupant lists stay out of storage, and rollbacks must preserve the 30-day sweep.
The gated `two-bot analytics-rollup <hour|day> <RFC3339 instant>` reads one UTC
bucket for `GUILD_ID` via `DATABASE_URL` and returns only aggregates.

## Live channel activity

Capture needs `TWO_EVENT_STORE_CHANNEL_ACTIVITY=1` and guild activity enabled.
Keep capture off until the protected production deploy offers `enable_statbot_capture`. That input
sets the managed Container's channel, member, lifecycle and voice/presence capture bindings.
The pipeline benchmark replays the lifecycle writer's member joins, message edits and deletes
with the other three, so the 16-exchange and 20% budgets cover the flags the release enables and
the busiest lifecycle path. Member leaves and thread, channel and role events are not replayed.
Use the exact main capture-budget run ID and arm the one-shot IDENTIFY directive
before initial activation. A later promotion must explicitly retain capture or use
the protected rollback with the previously pinned capture-off pair.
The gateway queues up to 2,048 rows in memory. A batch flushes at 128 rows or one second after
the writer starts collecting it. On shutdown the writer skips the wait and
attempts to drain the queue within its three-second shutdown budget. Overflow
and failed writes increment `two_bot_db_errors_total{op="other"}`.
Capture uses existing intents. Reactions keep channel and reactor IDs only.
Edits and deletes without a supplied actor need a retained matching create.

## Live guild lifecycle

`TWO_EVENT_STORE_LIFECYCLE=1` enables 30-day lifecycle metadata for server activity and join-risk analysis when retention executes and guild activity is enabled.
Guild creates include initial and recovered snapshots.
Edits and deletes keep erasable IDs and edit metadata, use receipt time, and share delivery keys with channel activity.

## Additional guild dispatches

All collectors require `TWO_RETENTION_MODE=execute`. Keep the gates off until the published policy covers each category.
`TWO_EVENT_STORE_GUILD_METADATA=1` adds voice effects, bulk-delete counts and reaction clears to the server operations and moderation signals.
`TWO_EVENT_STORE_POLLS=1` captures visible polls and internal per-member votes.
`TWO_EVENT_STORE_VOICE_STATUS=1` records channel status changes.
Use the [one-shot IDENTIFY directive](runbook.md#force-fresh-identify-first-production-boot-only) when changing subscriptions.

Poll votes flush with the next ordinary checkpoint, after five seconds, or at 128 buffered dispatches. Numeric columns hold IDs, counts and enum values. Opt-out and deletion remove member-attributed rows. Raw dispatches and individual poll votes follow the retention windows below. Voice effects and status changes use the voice analytics switch.

## Guild dispatch capture behavior

Which analytics switch gates each raw guild family, how to read `action_type`
and what a malformed frame does to the resume cursor. Every collector stays off
until its `TWO_EVENT_STORE_*` flag is `1` and `TWO_RETENTION_MODE=execute`.

### Switches by family

A dispatch is stored only while the guild switch for its family is on. The
checkpoint advances either way, so a switched-off family drops rows without
holding the replay cursor. A suppressed member's rows are skipped too, and rows
with no member identity are still stored.

| Switch | Raw `event_type` values |
| --- | --- |
| Activity (`activity_enabled`) | `GUILD_EMOJIS_UPDATE`, `GUILD_STICKERS_UPDATE`, `GUILD_SOUNDBOARD_SOUNDS_UPDATE`, `GUILD_SOUNDBOARD_SOUND_CREATE`, `GUILD_SOUNDBOARD_SOUND_UPDATE`, `GUILD_SOUNDBOARD_SOUND_DELETE`, `GUILD_INTEGRATIONS_UPDATE`, `INTEGRATION_CREATE`, `INTEGRATION_UPDATE`, `INTEGRATION_DELETE`, `WEBHOOKS_UPDATE`, `CHANNEL_PINS_UPDATE`, `AUTO_MODERATION_RULE_CREATE`, `AUTO_MODERATION_RULE_UPDATE`, `AUTO_MODERATION_RULE_DELETE`, `AUTO_MODERATION_ACTION_EXECUTION`, `GUILD_BAN_ADD`, `GUILD_BAN_REMOVE`, `MESSAGE_POLL_CREATE`, `MESSAGE_POLL_VOTE_ADD`, `MESSAGE_POLL_VOTE_REMOVE`, `MESSAGE_DELETE_BULK`, `MESSAGE_REACTION_REMOVE_ALL`, `MESSAGE_REACTION_REMOVE_EMOJI` |
| Voice (`voice_enabled`) | `VOICE_CHANNEL_EFFECT_SEND`, `VOICE_CHANNEL_STATUS_UPDATE` |

`MESSAGE_POLL_CREATE` is the stored name for a `MESSAGE_CREATE` that carries a
poll. The lifecycle and
channel-activity captures use the activity switch too. Live audit capture
(`GUILD_AUDIT_LOG_ENTRY_CREATE`) ignores it, [audit snapshots](#audit-snapshots)
require it, and no family here uses the presence switch.

The collector flags are separate from these guild switches and a row needs
both. `TWO_EVENT_STORE_VOICE_STATUS` reads only `VOICE_CHANNEL_STATUS_UPDATE`.
`VOICE_CHANNEL_EFFECT_SEND` is collected under `TWO_EVENT_STORE_GUILD_METADATA`,
so with that flag off it stores no row even while `voice_enabled` is on. Poll
frames use `TWO_EVENT_STORE_POLLS`.

### Overlapping captures

One dispatch can reach several captures:

- A new poll stores `MESSAGE_POLL_CREATE` here and `MESSAGE_CREATE` in channel
  activity. Neither replaces the other. Edits and deletes of its message come from
  the lifecycle capture, or from channel activity while the lifecycle flag is off.
- If the `TWO_EVENT_STORE_CAPTURE` writer and a raw family above ever claim the
  same dispatch, only the writer's row is stored. No dispatch does this today.
- Poll votes that wait for a checkpoint are stored in every case. The store
  accepts votes only through the activity batch. A commit that offers one as a
  direct capture fails and leaves the cursor unchanged.

### Reading `action_type`

`event_store.action_type` is one numeric column shared by two meanings:

- `AUTO_MODERATION_ACTION_EXECUTION` rows hold Discord's AutoMod action type
  (1 block message, 2 send alert, 3 timeout, 4 block member interaction).
- Cached audit entries (`GUILD_AUDIT_LOG_ENTRY_CREATE`, `SNAPSHOT_AUDIT_LOG`)
  hold Discord's audit action type, which reuses the same small numbers with
  different meanings.

Every consumer must filter by `event_type` before it reads `action_type`:

```sql
SELECT action_type, count(*)
FROM event_store
WHERE guild_id = $1
  AND event_type = 'AUTO_MODERATION_ACTION_EXECUTION'
GROUP BY action_type;
```

### Malformed frames and the resume cursor

The checkpoint commits after a dispatch is applied, so a frame that fails
before that point holds the resume cursor. Discord replays from the held
cursor after the restart.

| Frame | Effect |
| --- | --- |
| Gateway header that is not JSON or lacks a valid `op`, a HELLO with a zero heartbeat, or an op-9 packet with a bad flag | Stops the runner. The cursor holds at the last committed dispatch. |
| Dispatch Twilight types (`GUILD_BAN_*`, `GUILD_EMOJIS_UPDATE`, `GUILD_STICKERS_UPDATE`, `GUILD_INTEGRATIONS_UPDATE`, `INTEGRATION_*`, `AUTO_MODERATION_RULE_*`, `CHANNEL_PINS_UPDATE`, `WEBHOOKS_UPDATE`, `MESSAGE_CREATE`, `MESSAGE_DELETE_BULK`, `MESSAGE_REACTION_REMOVE_*`) whose payload Twilight cannot parse | Stops the runner (the dispatch worker records `gateway dispatch parse failed`) and holds the cursor. A frame that the automod, lifecycle or channel-activity capture already claimed is the one exception. |
| Dispatch only the collector reads (`GUILD_SOUNDBOARD_*`, `VOICE_CHANNEL_EFFECT_SEND`, `VOICE_CHANNEL_STATUS_UPDATE`, `AUTO_MODERATION_ACTION_EXECUTION`) with a payload the projection refuses | Stores nothing. The frame is not parsed as an event, so the cursor advances with the next commit. |
| Typed dispatch Twilight accepts that the projection refuses (a missing field, another guild, more than 256 KiB) | Stores nothing and the cursor advances. |
| Poll vote that fails projection | Stores nothing. Poll votes never reach the typed parser, so they cannot stop the runner. |

The [projection test](../crates/cutover/tests/guild_dispatch_capture.rs) and
[gateway fixture](../crates/bot/src/gateway_tests/guild_dispatch_capture.rs)
pin these rows and the cursor effects.

### What vote and reaction-clear rows can show

A vote or reaction clear must name its message to be stored, but the message ID
itself is not kept. `message_id` and `dispatch_ids` stay null on these rows.

| `event_type` | Columns set besides `id`, `guild_id`, `event_time`, `received_at` and `dedup_key` |
| --- | --- |
| `MESSAGE_POLL_VOTE_ADD`, `MESSAGE_POLL_VOTE_REMOVE` | `channel_id`, `user_id` (the voter), `dispatch_answer_id` |
| `MESSAGE_REACTION_REMOVE_ALL`, `MESSAGE_REACTION_REMOVE_EMOJI` | `channel_id` |

`event_time` is when the bot received the event, not when the member acted. `roles`
is `[]` by default and says nothing about the member.

These rows can show how many votes were added or removed per channel, member and
period, how many different members voted in a channel, and how often reactions
were cleared there. Opted-out and erased members are missing from the votes.

They cannot show:

- **Results, turnout or the leading answer of a poll.** `dispatch_answer_id` is only
  the answer's number within its poll, so votes from different polls share the same
  numbers. `MESSAGE_POLL_CREATE` keeps its message ID in `dispatch_ids` and its number
  of answers in `dispatch_count`, but a vote has nothing to join to them.
- **Which vote a removal takes back.** The same member can pick the same answer number
  in two polls of one channel.
- **Which message lost its reactions, which emoji, how many, or who cleared them.**
  Live reaction rows have no message ID either, so a clear cannot be subtracted from them.

For one known poll, the [`poll-voters` snapshot](backfill-runbook.md) reads the current
voters of one answer from Discord. Its `SNAPSHOT_POLL_VOTER` rows keep the poll's
`message_id` and the answer number in `entity_type`. They leave out members who
ever opted out or asked for deletion.

### Poll votes waiting when the bot stops

Votes wait in memory until the next ordinary checkpoint, the 128th vote or
five seconds after the first vote, whichever comes first. A presence update
normally leaves votes waiting. Rows and the resume cursor commit together, so
the saved cursor never passes a vote that still waits.

Stopping does not save the votes that still wait. A clean stop only finishes the
saves already queued, for up to 30 seconds. The next start decides what happens
to the rest:

| Next start | Votes that were not saved |
| --- | --- |
| Discord accepts the RESUME | The bot stores each eligible vote once if Discord replays it before the first `RESUMED`. `event_time` is when the bot receives the replayed vote. |
| Fresh IDENTIFY | **Lost.** The new session does not replay the old one, and `two_bot_gateway_missed_events_total` does not count them. |

The bot starts with a fresh IDENTIFY when it has no usable checkpoint, when the
checkpoint was last refreshed more than 15 minutes ago, or when the one-shot
directive is armed. It also does so when Discord refuses the RESUME.

The counter also misses two kinds of loss after an accepted RESUME.

- **Every restart.** A new process needs a new session to learn which servers the
  bot is in. After the bot commits `RESUMED`, it reads what Discord still sends on that
  session, for at most 2.5 seconds, and then sends IDENTIFY. It stores the votes that
  it reads. Votes that it does not get to in that time are lost, and so are votes cast
  before the new session starts.
- **A changed record.** If an erasure, a restore or an import changed the record, the bot
  passes over replayed events that name anyone without a `members` row, and the cursor
  moves past them. When the bot skips a presence update this way, it immediately
  queues a save of the waiting votes and that update's cursor.

When the next start does not resume, three groups of votes are lost:

- **Waiting in memory:** at most 127, normally from the last five seconds.
- **Queued but not committed:** normally one save or none. With a slow database, the queue
  holds up to 64 saves of at most 128 votes each. Two more can be outside it: the one
  being written and the one that did not fit. Reading pauses when the queue is full.
  While a restart opens its new session, up to 1,024 more wait in memory before that.
- **Cast while the bot had no session:** these never arrived. Only the length of the
  outage limits them.

If Discord ends the session while the bot runs, the waiting votes are saved before
the session is cleared.

## Retention and erasure wiring

The supervised retention job uses `event_time` for every family.
Raw captures move from 30 days to 13 months, cached Discord audit entries
from 45 days to two years, and individual reactions and poll votes from
90 days to 25 months. The previous windows still apply to records from
before the configured v12 publication instant. Execute drains up to six
10,000-row batches per 15-minute tick. The default dry run reports the full
eligible backlog. See [privacy.md](privacy.md#retention-and-explicit-exceptions)
for cutoff headroom, metrics and the per-run limit.

Member erasure matches `guild_id` and any of `user_id`, `actor_id`,
`target_id` or `inviter_id`. Analytics opt-out uses the same identity
predicate. It preserves live audit entries and deletes audit snapshots. The
write trigger checks all four identities for guild suppression in read-committed
transactions, except on live audit entries.
Identity-free rows still age out and are eligible for guild purge.

Before capture activation, apply the [member identity index](../crates/cutover/migration-candidates/event_store_member_index.sql)
as a standalone operation under the protected release procedure. Use the
[interrupted index recovery procedure](migrations.md#risky-statement-lint-required-with-one-advisory-rule)
if the build fails. Keep capture disabled until `pg_index.indisvalid` is
true for `public.idx_event_store_member_ids`. The protected capture dispatch
requires that index through the read-only migration-plan login and a successful
960-event capture replay on disposable PostgreSQL for the exact staged source revision.
The capture-on profile must stay at or below
16 logical SQL exchanges per event and within 20% of the capture-off profile.
The replay covers the message, edit and delete, voice, presence, member-update and member-join writers.

The backup restorer refuses archives whose analytics rows conflict with
their own suppression entries. It rolls back the restore.

## Server index

The count of [servers whose removal was missed](runbook.md#alert-retention-unqueued-servers)
reads this table only with a usable
[server index](../crates/cutover/migration-candidates/event_store_guild_index.sql). It must
be valid, cover every row, and be a B-tree that starts with `guild_id` in its default order.
An index that only has the name does not count. No migration builds it. Without it the count
is unknown or at least N, never 0.

| Measured on 43 million synthetic rows, 10 GB | Result |
| --- | --- |
| Read without the index | 13.3 s cold, 6.8 s warm. The limit is 5 s. |
| Read with the index | 8 ms cold, 0.4 ms warm |
| Index size and WAL of the build | 292 MB and 266 MB |
| `CREATE INDEX CONCURRENTLY` beside 100 captures per second | 20 s. The slowest capture took 0.24 s. |
| `CREATE INDEX` | 15 s, and no capture is written meanwhile |

Build it as a standalone operation under the protected release procedure:

1. Wait for a `retention_run` line in the log, then start at once. A retention run that
   starts during the build gives up after 5 seconds. Captures wait behind it for as long,
   and the voice and presence writer drops what it cannot store within 3 seconds.
2. Make sure that no long transaction is open, such as a backup. The build waits for it.
3. Run the query below. It is the check that the bot makes before each count. `false` means
   that the bot does not read this table. Follow the
   [interrupted index recovery procedure](migrations.md#risky-statement-lint-required-with-one-advisory-rule).

```sql
SELECT EXISTS (SELECT FROM pg_index
    WHERE indexrelid = to_regclass('idx_event_store_guild_id')
      AND indrelid = to_regclass('event_store') AND indisvalid AND indpred IS NULL
      AND pg_get_indexdef(indexrelid) ~ ' USING btree [(]guild_id[,)]');
```

`true` means that PostgreSQL can use the index, not that it always does. If it scans the
table instead, the count is slower but right. A read that takes over 5 seconds fails, and
the count is unknown.

## Daily channel counts

The rollup reads one guild, channel and UTC day when the channel-activity flag
is `1`. It returns counts by dispatch type from retained live writer rows.
Thread traffic counts under the thread channel ID. A list sync counts each
listed thread once per delivery. Counts reflect member erasure and opt-out
as soon as the raw deletes commit and age out with the 30-day raw window.
The reader has a two-second deadline and does not run as a background job.

## Home server overview rollup

In TWO, `/stats` replies privately to staff with Manage Server or Administrator and defaults to Week.
It requires message, membership and voice capture plus active retention, and takes precedence over a saved custom `stats`.
While capture is active, the gateway publishes the complete registry in place of early boot sync.

The overview reads captured activity for the past 24 hours, 7 days or 30
days. It counts distinct message IDs, membership joins and leaves, and
distinct accounts with a message or recorded time in voice. Captured
activity can include bots and webhooks. Voice minutes come from consecutive
state updates within the same gateway session, clipped at the reporting
boundary. Voice gaps over 12 hours and spans with no recorded end are
omitted. The top five text and voice channels are ranked separately.

The query uses a read-only transaction and caps both its statement time and
its input rows, failing the whole report if a bound is exceeded. The
`two_bot_event_store_rollup_bucket` marker lets the sizing telemetry in
[#3121](https://github.com/TogetherWeOwn/two-bot-next/pull/3121) identify
the query. The read uses the shortest raw retention window for all cohorts
and stores no derived rows. It excludes opted-out accounts and pending
erasures, and filters older captures for completed erasures.

When the protected history import has stored daily totals, `/stats` appends an
**Imported history** section: the message total, the number of distinct UTC days and the
first and last day. These totals are older than the live window and carry no member or
message identifier, so opt-outs and erasure leave them in place. They disappear while
guild activity analytics is off or a guild purge is queued. A failed read omits the section
and keeps the live report. A section that never appears after an applied page means the
page wrote no totals, such as a page of recent messages only.

## Operations

### Sizing telemetry

Read `two_bot_event_store_` metrics from the authenticated `/ops/metrics?view=event-store` route (`/metrics?view=event-store` in the container).
The sampler reads every 15 minutes with capture and retention execute enabled and serves zeros with capture off.

| Metric suffix | Reading |
| --- | --- |
| `capture_enabled`, `sample_timestamp_seconds` | Configured capture and retention gates, and time of the last successful storage sample. |
| `rows_estimate{kind}` | Table-wide live row estimate apportioned using PostgreSQL ANALYZE frequencies. `other` includes kinds outside the metric vocabulary and rows the catalog could not attribute. Rare kinds can appear as zero. |
| `table_bytes`, `index_bytes` | Allocated table bytes including TOAST, and allocated index bytes. Add them for total size. |
| `growth_bytes_per_day` | Signed net change in allocated bytes normalized to a day, over up to a day of samples since boot. The first sample has no rate. |
| `backfill_lag_seconds`, `backfill_lag_observed` | Age of the latest committed history page cursor for the configured guild, observed when the cursor table has at most 1,024 rows. |
| `rollup_calls`, `rollup_latency_seconds`, `rollup_latency_observed` | Calls and mean execution time since the last stats reset, once `pg_stat_statements` observes the tagged `analytics-rollup` CLI query under the bot's database login. |
| `rollup_cpu_seconds`, `rollup_cpu_observed` | Cumulative execution CPU where `pg_stat_kcache` provides it. PlanetScale exposes CPU and latency through Query Insights under the `two_bot_query=event_store_rollup` tag. |

### Lag threshold

A `two_bot_gateway_missed_events_total` increase between keepalive samples
is a capture gap, not a backlog: the gateway never received those
dispatches, RESUME does not replay them, and no backfill can reconstruct
them. Handle it exactly like the existing missed-events alert in the
[runbook](runbook.md#alert-gateway-missed-events).

Capture lag is the spread between `received_at` and `event_time` per
`event_type` over a window. The `two_bot_event_store_consumer_lag_seconds`
gauge exposes the newest observed spread (`0` when unobserved), and the
`event_store_consumer_lag` Worker rule tickets when it stays above one
keepalive window (about 60 s) across three consecutive valid samples; the
staging verify query below remains the manual check. Treat such a spread as a
missed-events-equivalent: scrape the authorized `/ops/metrics` path,
correlate disconnects and recent deploys, and do not restart the container
to clear the counter. A replacement resets baselines without recovering
the gap.

### Backfill-no-replay rule

Backfill writes are insert-only. Catch-up uses guild-scoped `event_store` metadata
within the 30-day raw window, reserving one 15-minute sweep interval. History at
or beyond that cutoff goes directly to anonymous daily counts per channel with
no stored author IDs or per-message rows. Backfill excludes authors with current
opt-outs, prior opt-out receipts, or pending deletion requests. Opting back in
resumes live capture.
Message backfill also skips history through the completion time of a fulfilled
deletion request. Snapshots are stricter: any deletion request excludes the
member, pending or completed. The retired `backfill_history_messages` table must stay
empty. A backfill or repair run may only insert capture rows
with fresh `dedup_key` values; it must never `UPDATE` or `DELETE` existing
rows (history is not rewritten) and must never replay an uncertain Discord
effect. A capture row proves observation, not that a Discord mutation
happened: never drive moderation, role, channel or announcement writes from
store rows, and never re-issue a mutation because its capture row is
missing. Quiesce capture before member erasure per
[privacy.md](privacy.md#procedure): live activity, backfills and replays
after commit can recreate erased rows, and a backfill that would re-insert
erased data needs fresh authorization first.

### Audit snapshots

`backfill-metadata --snapshot=audit-log` stores past audit entries as
`SNAPSHOT_AUDIT_LOG`. The safety exception for live audit capture does not
apply to them:

- The command stops with an error while guild activity is off.
- An entry is left out when its actor or target is opted out, has ever opted out,
  or has a deletion request in any state.
- An opt-out deletes stored snapshots that name the member as actor or target.

Snapshots and live audit entries share one retention window, and full member
erasure deletes both. See the
[comparison in privacy.md](privacy.md#audit-entries-live-capture-and-snapshots).

### Staging verify steps (read-only)

Run these through the existing authorized staging read path. They write
nothing: never migrate, reset or seed staging for verification.

1. Count rows per `event_type` over the soak window and confirm every
   expected family appears with none dominating beyond its dispatch share.
2. Confirm `dedup_key` uniqueness holds (no duplicate keys) and that a
   redelivered dispatch inserts nothing.
3. Confirm the forbidden columns are absent via `information_schema.columns`
   and that sampled newest rows hold ids, timestamps and enums only.
4. Report the `received_at - event_time` spread per `event_type`; a spread
   above one keepalive window across consecutive windows is a lag finding,
   not a pass.
