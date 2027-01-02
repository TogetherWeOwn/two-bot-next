# Member data and operator erasure

This is an engineering inventory and runbook, not a new legal retention policy.
It describes the **migrated Next schema**, not legacy tables that do not exist here.
Discord-side message deletion, automatic retention timers and production execution
are outside this implementation's scope.

## What is stored

- Music favorites (`music_favorites`): guild/member IDs, MusicBrainz recording
  IDs and an internal row ID for ordering. The only member music preference
  (`music_member_settings`) is whether to show the member's name when their
  favorite is picked. It defaults to off. Both tables are covered by
  guild-scoped member erasure. `/privacy delete`, operator erasure and leaving
  the server delete both tables' rows for the member. A leave purges the rows
  in the gateway checkpoint transaction even while music is off. With music on
  (`TWO_MUSIC_ENABLED=1`, or the staging dry-run `TWO_MUSIC=1`), a leave also
  advances `music_member_erasure_fences`. A
  privacy-suppressed member's leave records neither a departure time nor a
  fence. Writes need a current join, a fresh interaction after it and the
  cutoff, and no deletion request. Privacy-suppressed members can also remove
  favorites saved before they opted out. `/music remove-favorite` and
  `/music clear-favorites` work outside voice and acknowledge privately.
- Private playlists (`music_playlists`) hold guild, owner and playlist IDs,
  a name (100 characters max) and timestamps. `music_playlist_items` holds
  playlist IDs, positions and recording IDs. Access is guild- and owner-scoped,
  names are redacted in diagnostics, and writes respect the member erasure cutoff.
  `/privacy delete`, operator erasure and server departure clear both tables for
  the member. Members who opt out can still delete their saved playlists.
- Server play history (`music_play_history`) keeps the newest 200 plays per guild.
  Rows hold the guild ID, MusicBrainz recording ID, start time, source (queue,
  similar or radio) and, when permitted, the queue requester's Discord ID.
  Retention deletes plays older than 90 days, and reads enforce the same limit.
  `/privacy delete`, operator erasure and leaving remove the member's plays.
  Clear history and guild purge remove the guild's plays.
- The live queue is held in the player's memory. So that a release can bring it
  back, the Music Worker's Durable Object keeps one copy per live session: song
  IDs and lengths, position, loop, shuffle and pause state, the voice channel ID
  and requesters' Discord IDs. A playing player overwrites it every 5 seconds.
  It is deleted when the session ends or the queue has been restored, and no
  later than about 3 minutes after the player stops saving.
- A live music card can tag requesters and the member whose favorites are playing.
  Every edit hides tags for members with a pending deletion request or an
  erasure or departure fence since the session opened. The player resends an
  unchanged page with tags about every 30 seconds. These automatic checks
  also hide opted-out members because their departures leave no fence.
  An ordinary edit can still show their tags until the next check.
  A rate limit, outage or failed edit can delay removal. If the check is
  unavailable, the edit hides all tags until a later check succeeds.
- Discord guild/member IDs, join/leave/activity milestones, invitation attribution
  and event metadata (`members`, `events`, `invite_snapshots`). A late message whose
  milestone could not be corrected waits in `backfill_cursors`: its time, its channel
  ID and the row ID of one of the member's milestones, without the member ID. A rollback
  export adds a hash of that row's key and time. After an
  erasure or opt-out that row is gone. The running bot deletes the note within about
  30 seconds, or when it starts next.
- XP totals, awards and cooldowns, seasonal projections, rank projections and raid exclusions
  (`member_levels`, `member_season_xp`, `xp_awards`, `xp_cooldowns`, `member_ranks`, `member_exclusions`).
- Join-risk evidence copied from legacy anti-raid scoring: member ID, account
  age, join time, score and reasons (`join_risk_flags`). Erased by member ID; the
  legacy TEXT `event_id` and `reasons_json` are also checked for the snowflake.
- Anti-nuke containment evidence: the executor and target IDs of observed audit
  events and the incidents they triggered (`containment_events`,
  `containment_incidents`). Erased with the member (as executor, as target, or
  when a serialized result names them); incidents go first because they
  reference their trigger event. An in-flight (`containing`) or `uncertain`
  incident is a replay/block guard and makes erasure refuse until it settles.
- Tickets: `tickets` and `ticket_transcripts` (opener or claimer).
  Each transcript is kept after close for the period in the ticket's opening
  notice, which is 90 days unless `tickets.transcript_notice` is `2 years`.
- Giveaways: `giveaways` (host), `giveaway_entries` (entrant) and `giveaway_draws`
  (winners and replaced winners of each round). Erasure deletes the member's entries
  and every giveaway they hosted. A draw of somebody else's giveaway stays for its
  other winners, with zeros in place of the member's ID. A winners post that the bot
  starts to send after the erasure does not name the member.
- Temporary voice rooms: each tracked room stores its current owner and original
  creator IDs (`voice_rooms`), erased by either. Each accepted room create also
  leaves a reservation row with the requesting member's ID and a timestamp
  (`voice_create_reservations`, the rolling burst and cooldown history), erased
  with that member once settled. Unsettled reservations defer member and guild
  deletion while voice recovery may still need their channel witness or cap
  hold. Erasure removes the tracking rows
  only, never the Discord channel. Creator-channel configuration
  (`voice_creators`, including V9 text-channel name/viewer-role settings) and
  companion text-channel records (`voice_text_companions`, Discord channel IDs
  plus the creation-time settings snapshot) store no member IDs and are
  untouched by member erasure. A room's private flag and Join channel ID
  (`voice_rooms`) hold no member IDs. Its block list (`voice_room_blocks`) does:
  erasure removes the erased member's rows from every room's list, and a room
  erased with its owner takes its whole list with it (the rows cascade). Its approved-grant
  witness (`voice_join_grants`) does the same: erasure removes the erased member's rows from
  every room's grant list, and a room erased with its owner takes its grants with it
  (the rows cascade). Its owner-grant journal (`voice_owner_grants`) records
  prospective recipients, pending or completed: erasure removes the erased
  member's rows by (`guild_id`, `member_id`), and deleting a parent room
  removes its journal rows through the migration's `ON DELETE CASCADE`.
  Event voice presence spans (`event_voice_presence`) record per-member
  join/leave spans: erasure removes the erased member's rows, guild-scoped
  through the scheduled-event mirror. The channel claim row
  (`event_voice_channels`) carries no member identity and is untouched.
  Erasure removes database tracking only, never the Discord channel.
  Guild room-command controls
  (`voice_access_controls`: creation switch, required role ID, per-command role
  IDs) and room logging settings (`voice_logging_settings`: detail level, notice
  channel ID, mention role ID) hold channel and role IDs only and no member IDs.
  The room vote-kick audit trail (`voice_vote_kick_audit`: one row each for a
  vote's start or refusal, its result and its enforcement outcome, with fixed
  outcome codes and no names, text or interaction tokens) stores the initiator
  and target member IDs, so erasure removes every row where the member is
  either one. It records a room-scoped disconnect, never a guild kick.
  The event-store voice shape (`event_store`) is provisioned by the S4 migration
  for a future gateway writer (guild / member / channel / session IDs plus a
  nullable `message_id` for S1 message-row coexistence, timestamps and enum
  mute/deaf/video/stream flags, no audio, transcripts, tokens or endpoints);
  erasure already removes every row for the member.
- The Member count ([member-count.md](member-count.md)), off by default, reads saved
  voice sessions and stores nothing. While it is on, the bot keeps the member ID and time
  of each voice join and leave in memory for a day. Older ones are removed at the next
  voice event or count, which runs every 10 minutes. Its result has no IDs and no number
  about fewer than five people.
- Thread lifecycle and membership history (`event_store`: one row per
  THREAD_CREATE / UPDATE / DELETE, one row per listed thread per
  THREAD_LIST_SYNC fan-out, one row per THREAD_MEMBER_UPDATE / REMOVE delta).
  Rows hold guild, thread and parent IDs, the archived / locked / invitable
  state enums and member IDs on member-delta rows (also embedded in
  `dedup_key`), with no names, topics or message content. Member erasure
  deletes the member's rows by guild ID plus user ID.
- Event RSVPs and attendance/community facts, including attribution and compound
  voice-session/event keys (`event_rsvps`, `community_facts`). Scorecards normally
  store aggregates; the erasure plan also checks their serialized payloads.
- LFG posts, creators, role slots and member signups; feed configuration, creators
  and delivery state. Sticky bodies and their creator/editor IDs are stored. Scheduled messages store creator/editor IDs and are erased with them.
- Moderation, announcements, automation and operational audit rows, actor/target
  IDs, reasons and metadata. Some legacy-compatible payload columns are arbitrary
  TEXT, not database-validated JSON. The event-store capture (`event_store`:
  stage-instance, interaction-observe and audit-log-entry rows with IDs and
  enum fields only, no free text, plus invite rows with the code hash and the
  inviter ID and scheduled-event rows with IDs and status/entity-type enums)
  stores actor/target/user/inviter member IDs, erased as any one of them.
- Additional guild dispatches keep IDs, flags and counts. Opt-out and erasure remove attributed rows. See [event-store capture](event-store.md#additional-guild-dispatches).
- Automod violation counts and once-per-message ledgers store member and message
  IDs and filter names, never content (`automod_violations`,
  `automod_processed_messages`). Per-delivery replay claims may keep a matched
  author ID (`automod_delivery_claims.matched_author_id`). Settled claims
  (result recorded) are erased with the member; an unsettled claim (in flight,
  started, counted or released without a result) is a replay guard and makes
  erasure refuse until it settles, so a gateway retry cannot sanction twice.
- Temporary bans (`moderation_scheduled_unbans`, `moderation_member_bans`). Only these
  two rows lift the ban, so erasure keeps them until the ban has ended. A ban can last up
  to 365 days. It keeps the member ID, the request ID, the times and the state, and it
  clears the staff's reason. The first retention run after the unban is done, cancelled
  or replaced by a `/ban` deletes both rows and what the bot recorded about that unban.
  If staff lift the ban in Discord, before or after the deletion, the bot asks Discord
  whether the ban is gone and then cancels the saved unban. If the bot misses the lift or
  gets no answer, the rows stay until the ban was to end. In a server that the bot left,
  the purge of the server deletes them. If another ban of the
  member is just being sent, erasure waits for its answer. If the bot stopped while it
  sent a ban or an unban, staff settle it with `reconcile-member`. After a database
  restore the bot no longer lifts these bans itself. Then staff do it in Discord, and the
  rows go at the latest when the ban was to end. `erase-member` prints how many rows it
  kept.
- Self-role audit and panel claims store member IDs, role effects, lease/recovery
  state and outcomes. Settled member records are covered; unresolved role effects
  or active leases refuse erasure rather than discard reconciliation evidence.
- One moderation ledger row is retained through erasure: a channel request an
  operator reconciled and released (`moderation_idempotency`, `done` /
  `operator_released`). Its Discord effect was never proven, so the row is the
  replay fence that keeps a delayed delivery of the old key from repeating the
  mutation. It retains guild/key scope, action, terminal state/outcome, generic
  result and timestamps. The caller-supplied key may itself be a member snowflake;
  if so, that identity-bearing key remains in this tombstone after erasure because
  changing or deleting it could let delayed delivery repeat the uncertain
  mutation. Release replaces both the obsolete ownership token and actor-derived
  request hash with fixed non-identity `operator_released` markers; the original
  token and hash are redacted from inspection and audit snapshots. Linked
  `moderation_audit` rows, including matching keys and free-text reasons, remain
  covered by the erasure manifest.
- Internal action/replay ledgers store actor/target/resource IDs and outcomes,
  with hashed keys/nonces/event identities. Settings and immutable settings audit
  store operator attribution and JSON policy configuration.
- Aggregate counters/probes, gateway checkpoints and shared role/event
  configuration also exist, but are not member activity records. Game-activity
  analytics (`game_activity_guild_aggregates`: per-guild per-game play/in-voice
  millis plus session counts, flushed hourly from the voice runtime's
  in-memory collector) belongs to this class: guild-keyed rows with no member
  column. Flushes filter opt-outs, raid exclusions, departures and known bots.
  Disabled guilds drop buffers. The gate read and upsert share one serializing
  transaction holding the suppression table, so an opt-out landing mid-flush
  either filters out of that flush or waits for its commit. The voice toggle
  is independent: with voice off but
  presence on, play aggregates still persist while voice-derived `in_voice_ms`
  stays 0 (voice spans drain and drop). The table is not a replay fence and
  holds no fence rows; member erasure and opt-out purges have no row to delete
  there. Stale rows do expire by age on the retention cadence (see
  [Retention](#retention-and-explicit-exceptions)): aggregates whose
  `updated_at` is older than the horizon are deleted per guild.
  Operators read these rows through the [game-activity aggregate
  report](game-activity-report.md).

The authoritative, ordered deletion manifest is
[`member_erasure_plan.json`](../crates/cutover/src/member_erasure_plan.json).
Each row matches the guild **and** any covered identity, not just the main subject
column. A row matching several columns is counted/deleted once. Known serialized
metadata and compound identifiers use digit-boundary matching for the supplied
snowflake, which also handles malformed TEXT JSON and nested numeric/string IDs.
It is intentionally conservative: an unrelated standalone numeric value equal
to that snowflake also matches. This is not a general personal-data recognizer:
encoded/hashed identities, names, arbitrary prose without the ID, or a novel
identity-bearing field require source review and an explicit manifest update.

## Voice Seeding and lobby cards

Where enabled, `voice_seeding_daily` stores eligible solo seconds, XP and Sparks by UTC day.
`member_voice_seeding_stats` keeps lifetime Spark and join counts and Lobby Starter streaks.
`member_badges` keeps Founding Regular badges. `voice_spark_events` records the starter, first joiner,
pair, room and timing. The bot uses voice state and visible presence without recording audio.

`#voice-lobby` cards show the room, starter's display name, visible game and optional note. Alerts ping
the opt-in `@Voice Open` role. `lobby_beacons` stores card state and message references. Closed beacon
records and Spark detail expire after 90 elapsed days. Posted cards stay in Discord, where moderators
can remove them on request.

`/quiet session` stops cards for one session. `/quiet always` sets `member_beacon_opt_outs` and `/quiet off`
clears it. `/privacy leaderboard-opt-out` hides you on `/leaderboard`, the website's leaderboards and
other members' `/rank` lookups, and leaves you out of their counts. Hiding on your website profile or
asking server staff to hide you does the same. Each choice is kept apart in `leaderboard_hides`:
`/privacy leaderboard-opt-in` clears only the Discord one, and you stay hidden while any other holds.
XP, levels, roles and rewards are unchanged.
A completed [analytics opt-out](#member-opt-out-per-user-per-guild) hides you the same way. It also deletes
your solo totals, streaks, badges, closed card records and every Spark that names you in either role, then
stops new ones. A request under review deletes and hides nothing. The other member keeps their own totals.
Your open card closes on Discord and its record is deleted when it closes. While opted out you start no new cards.
However you hide, when ranks are available, only you can see your own rank with `/rank`, in a private
reply: your XP and the position you would have, counted with the members shown. While ranks are
unavailable, they are unavailable to you too, and `/rank` and `/leaderboard` say "Ranks are currently unavailable."
The private `/privacy status` reply shows your analytics setting and your Discord leaderboard choice for this
server. It does not say whether you appear, because the website and staff can also hide you.
Use `/quiet` to control lobby cards.

`/privacy delete` erases guild-scoped totals, badges, beacons, preferences and Spark detail for either role,
including pair IDs and the deduplication key. Partners keep earned totals. Accepting the request closes
the member's active card where enabled. Other cards' notes follow their author's lifecycle. Set preferences
again after erasure to keep cards or board visibility disabled.

Individual data stays in TWO's bot and member-only surfaces, outside ad platforms. Public `/join` uses aggregates.

## Member opt-out (per-user, per-guild)

**For members:** in production, `/privacy opt-out` asks for a review and changes
nothing by itself. See [Asking for a review](#privacy-opt-out-asks-for-a-review).
An approved opt-out covers one server (guild). It changes nothing in another one.
When your opt-out runs, the bot:

1. Deletes analytics records that identify you in that guild: your `events` rows
   (including rows that merely mention your ID in serialized metadata, with
   the same guild+identity matching as member erasure), your `members`
   projection row, any invite-snapshot rows attributing invites to you, and
   your `community_facts` rows (message, voice and join facts, matched by
   actor plus metadata/source-event/idempotency-key like member erasure).
   It also deletes raw `event_store` analytics captures that name you as
   the user, actor, target or inviter, and your Steam links and games.
   Your activity totals go too: XP and levels (`member_levels`), seasons
   (`member_season_xp`), awards and cooldowns (`xp_awards`, `xp_cooldowns`),
   Voice Seeding totals and streaks (`voice_seeding_daily`,
   `member_voice_seeding_stats`), Sparks in either role
   (`voice_spark_events`), badges (`member_badges`), member-list catch-up
   rows (`member_catchup_members`), event voice presence (`event_voice_presence`,
   `event_voice_sessions`) and closed lobby cards you started
   (`lobby_beacons`). The age of a row makes no difference.
2. Installs a suppression entry for your (guild, member) pair. From then
   on, every gated write seam drops future per-user persistence for that
   pair: event writes, activity/bot-flag upserts, onboarding prompt and
   selection rows (an opted-out member is not sent welcome prompts, because
   sending one would persist per-user state), community-facts writes
   (message facts follow the activity switch, voice facts the voice switch,
   join/rules facts are suppression-only), invite-attribution writes
   (invite use counts keep counting, with the inviter field blanked), and
   the standalone capture's counter baseline. The raw `event_store` write
   guard drops attributed analytics rows for the suppressed pair, including
   replayed or backfilled writes. Live audit entries are the one exception.
   See [Audit entries](#audit-entries-live-capture-and-snapshots). A join
   attributed to your invite keeps the joiner's row but with your inviter field blanked.
   Anonymous aggregate counters keep counting throughout.
   XP awards, Voice Seeding credit, badges, lobby cards, event voice
   presence, seasonal decay and the MEE6 import also skip the pair, and
   `/rank` and the leaderboards leave you out.
   Staff who use `/attendance` for you get the same reply as for a repeat, a full
   event or a failed save. It does not say which one applied.
3. Writes exactly one audit receipt: the guild/member scope plus the
   actor label and the database timestamp.

Moderation, audit, ticket, voice-room and settings rows are not
part of an opt-out: they serve safety, delivery and accountability, not
analytics. Your Discord roles stay, including a Member role that staff
granted, and so does their `member_ranks` copy. Raid exclusions, RSVPs,
music data and your saved preferences also stay. A member who needs full
removal should request erasure (see Procedure below), which is a separate
reviewed operation.

Opting back in removes the suppression entry only; it does not restore
already-purged rows. XP, streaks and badges start again from zero. New
activity persists, but XP and Voice Seeding refuse activity that began before
the latest opt-out receipt, so a late or replayed write cannot bring deleted
data back. An operator's `rollback-delta import` keeps such rows out too, as long as it
gets the [last export](rollback-delta.md#members-who-were-erased-or-opted-out). It also
ends an opt-out that a member took back
[after the backup](rollback-delta.md#members-who-opted-in-again). The event
attendance writer, which nothing calls yet, still accepts a join seen up to one
minute earlier. The MEE6 import and `backfill-metadata` still leave the member out. The re-enable itself writes no
purge receipt (the receipt table records purges, one row per purge).

Members resume with `/privacy opt-in` and check with `/privacy status`. Where the
opt-out policy is off, `/privacy opt-out` runs this at once. The command acts only
on the invoker in the invoking guild and writes the receipt with the fixed
`member:self-serve` actor label.
A server operator can execute an approved opt-out through the reviewed
`opt_out_member` service with an explicit operator actor label, against a
disposable/staging binding first per the rollout gates. Either actor label
carries attribution only: never put a member ID, content, count or secret
in it. The command for that is in [Opt-out requests](runbook.md#opt-out-requests).
After a restore, use `two-bot repeat-privacy` instead, because `privacy-opt-out` purges
nothing for a member who is already opted out. It only stores that somebody asked again.
An older version does not store that either, so do not use one on a restored database (see
[Requests during a rollback](rollback-delta.md#requests-during-a-rollback)).

Opt-out and opt-in serialize per `(guild, member)` in the privacy service,
including assisted operator calls. The transaction takes a pair-scoped
advisory lock before checking suppression or taking the existing purge
locks (5-second lock timeout, 15-second statement timeout). Concurrent
opt-outs produce one purge and receipt; already-suppressed calls take no
purge lock and write no receipt. They only move the time of the opt-out to now,
or right after the newest receipt and the last saved position of the bot if the clock is
behind these. So an import after a rollback does not end an opt-out that was asked for
again in the restored database (see [Members who opted in again](rollback-delta.md#members-who-opted-in-again)).
A first opt-out with no stored activity
still installs suppression, writes its receipt and gets the opted-out reply.

For member self-serve, the service checks the existing 10-minute receipt
cooldown under that same pair lock, after suppression. Already-suppressed
taps get the already-opted-out reply, not a cooldown reply. A recent receipt
on an unsuppressed pair gets the cooldown reply without reinstalling
suppression or writing a receipt. Replies use the service's explicit
outcome, not a preflight read or a zero-row purge count. Assisted operator
calls remain exempt from the member cooldown.

An opt-out made before XP, streaks, badges, Sparks and lobby cards joined the
purge stays in force and keeps its rows until normal retention or
`/privacy delete` removes them. They are hidden from `/rank` and the
leaderboards while the member stays opted out.

### `/privacy opt-out` asks for a review

`OPT_OUT_POLICY_EFFECTIVE_AT` holds the one instant from which `/privacy opt-out` asks for
a review, as Privacy Policy version 16 says. Production sets it to `2026-12-23T23:18:33Z`.
Staging does not set it. Missing, invalid or not in UTC means off, and `/privacy opt-out`
then opts the member out at once. What counts is when the member sent the
command. The instant does not divide stored data into old and new, and nothing is deleted
because of it. No other `/privacy` command changes, and `/privacy delete` stays the same
for everyone.

From that instant a member who is not opted out yet gets two choices, privately:

| Choice | What the bot does | The member's data |
| --- | --- | --- |
| Keep counting | Says that nothing changed and names `/privacy delete` | Unchanged. Counting goes on |
| Ask for a review | Asks the server owner to decide, through `DISCORD_STAFF_ALERT_CHANNEL_ID` | Unchanged while the request is open and if it is declined. Counting goes on |
| Ask for a review, but the message to the owner fails | Tells the member that nobody has the request yet | Unchanged. Counting goes on |

- **No automatic decision.** Neither choice writes to the database, changes a role or
  affects membership. Only a person can opt the member out, with the steps in
  [Opt-out requests](runbook.md#opt-out-requests).
- **Location.** The bot does not ask where the member lives or which right they mean. The
  message to the owner says only who asked.
- **Existing opt-outs.** A member who is opted out does not get the choices, and an old
  message with them does not ask the owner. If they ask to be out again, with the command
  or that message, only the time of the opt-out moves to now. `privacy_opt_outs` stays the
  only source of who is opted out.

**Policy note (verified 2026-10-12):** the live Discord Developer Policy
now lives on Discord's developer support help center (the old
`discord.com/developers/docs/...` URL redirects there). A direct fetch
from this sandbox on 2026-10-12 was blocked after the redirect chain
(301, then 307, then 403 bot detection), so this document makes no claim
about the policy's current text. Before citing Discord policy in a member
answer, open the live page and quote what it says that day.

### Audit entries: live capture and snapshots

`event_store` holds Discord audit entries from two sources. Only live capture is
exempt from opt-out, for safety. Both sources are off by default and need
`TWO_RETENTION_MODE=execute`. Live capture also needs `TWO_EVENT_STORE_CAPTURE=1`,
and snapshots need `TWO_DISCORD_SNAPSHOT_BACKFILL=1`. The table describes each
source once it is on.

| Rule | Live capture (`GUILD_AUDIT_LOG_ENTRY_CREATE`) | Historical snapshot (`SNAPSHOT_AUDIT_LOG`) |
| --- | --- | --- |
| Actor or target is opted out | Stored | Not stored |
| Actor or target opted out before, then came back | Stored | Not stored |
| Actor or target has a deletion request, pending or completed | Stored | Not stored |
| Actor or target opts out after the entry was stored | Kept | Deleted |
| Guild activity switch is off | Stored | The snapshot command stops with an error |
| Retention window | Audit entry window | Audit entry window |
| Full member erasure | Deleted | Deleted |

Erasure deletes the entries stored at that time. It does not stop live capture,
so a later audit entry that names the member is stored. Both sources share the
[audit entry window](#retention-and-explicit-exceptions).

## Retention and explicit exceptions

Event tools store host-written templates and reminder timing as server settings.
Hosts can delete individual templates. Scheduling keeps a request digest and any
confirmed Discord event ID to prevent duplicate events. The next scheduling
attempt drops records older than 366 days. Guild purge removes the settings and
scheduling records.

Each event reminder records the start time it was for, so a moved event gets one
reminder for each start. The record names the server and event but no member. The
reminder check runs every 15 seconds and deletes the record 130 minutes after it
was made. A nightly backup can hold a copy until that backup is removed.

The retention module (`two-bot-cutover::retention`, migration `0438`)
applies rolling retention windows. The legacy settings use 30 days for raw
presence and voice, and 45 days for the audit-log cache, which includes both
live audit entries and audit snapshots. The 72-hour receipt target
requires full schema coverage, scoped reservation deletion and settled replay
guards. Migration `0489` gives the runtime a settled-only deletion operation
while preserving the reservation ACL used by the prior release. A missing
operation or grant keeps both drains queued. Standalone erasure needs
migrator-only audit access.

Store migration `0409` created `backfill_history_messages` with author IDs
and no guild key. The table is retired and must stay empty. The legacy
writer and the `0490` statement trigger refuse runtime writes.
Do not populate it without a guild key and a reviewed erasure plan. Both
drains and standalone erasure require proof that it is empty. Execute
holds a writer-excluding lock through commit and dry run uses a read-only
snapshot. Populated or unverifiable history defers the drains while
independent age expiry continues.

Bounded history catch-up routes metadata through guild-scoped `event_store`
within the 30-day raw window, reserving one 15-minute sweep interval. Opt-out
and erasure rules apply. History at or beyond the cutoff may contribute
directly to anonymous daily counts by channel, with no persisted author ID
or per-message row. Future capture and catch-up implementations require
separate default-off environment gates. Enable them only after Privacy
Policy v10 is live.

Raw event attendance sessions age from `joined_at`, whether open or
closed. Spark details age from occurrence, and closed lobby beacons age
from closure. Their previous window is 90 elapsed days. After the v12
cutover, the window is 25 calendar months for new records. A beacon created
before the cutover keeps its old window even if it closes later. Attendance
windows, open beacons, and aggregate and badge lifecycles have their own
rules. Member erasure and guild purge can remove detail early. The
`voice_seeding_detail_expired` counter totals Spark and beacon detail.

Community records (`community_facts`) age from `occurred_at` and follow the class
of data they copy:

| Fact | Class in the policy | Collected before v12 | Under v12 |
| --- | --- | --- | --- |
| Messages, voice starts and ends, joins, rules acceptance | Raw server events | 30 days | 13 calendar months |
| Host check-ins (`event_attended`) | Detailed attendance | 90 elapsed days | 25 calendar months |

The `community_facts_expired` counter totals them. A record whose time cannot be
read is kept until it is repaired. Weekly scorecards hold totals and have no age
limit.

Long-term aggregates (counts, streaks) are not purged by age except for game
activity and hourly voice heat. Game-activity guild aggregates
(`game_activity_guild_aggregates`) expire by `updated_at` age on
the retention cadence (default 90 days, `TWO_GAME_ACTIVITY_AGGREGATE_RETENTION_DAYS`
accepts 1..=36,500 days and any missing, malformed, or out-of-range value
falls back to 90 days, only when `TWO_RETENTION_MODE` is exactly
`execute`; dry runs count the visited page's full stale rows without deleting).
Each production pass visits at most 32 candidate guilds and deletes at most
500 rows per visited guild (test builds page at 4 x 10 to keep fixtures
meaningful): tens of single-statement deletes per tick, far inside the
120-second attempt budget, for at most ~16k rows per 15-minute tick
(~1.5M/day). Each per-guild delete runs with `lock_timeout = '5s'` / `statement_timeout = '15s'`
(plus a 15 s pool statement timeout), so a lock held by a stuck session fails
that guild fast as an isolated retryable error instead of blocking the pass
until the supervisor cancels it and pins its pooled connection. The cursor is
written per guild immediately before that guild's delete, so a failed or
cancelled pass still advances past the last attempted guild and the next pass
reaches the later guilds on the same page, even when the whole fleet fits on
one page; `guilds_deferred` counts
eligible guilds after the visited page (zero only at the end of the eligible
list), so backlog lag is observable via `guilds_deferred`/`stale_rows` with no
per-guild labels. Dry-run totals are a same-predicate upper bound per pass
(execute deletes at most the per-guild batch), not an exact future-delete
promise under concurrent writes. After
expiry a returning game's totals restart from zero with no marker. Apart
from that window, a departed guild's rows go only through
the guild-purge queue keyed on a true guild removal (a rejoin cancels the
queued purge). The live gateway invokes the queue/cancel paths on real
`GUILD_DELETE`/`GUILD_CREATE` dispatches (outage payloads never queue; an
available rejoin cancels before the next run), and the supervised retention
job runs on a bounded schedule: a dry run that deletes nothing unless
`TWO_RETENTION_MODE` is exactly `execute`.

For hourly voice heat (`voice_heat_hours`), the same job uses a strict cutoff:
rows whose hour starts more than 35 elapsed days before the sweep qualify.
Dry runs count those rows without deleting; `execute` deletes them once the
reviewed role plan grants the runtime access. Until those grants are applied,
the runtime parks the heat sweep in both modes. The role plan does not start a
collector or grant the website reader access to the underlying table.

No other automatic age-based purger is installed: do not claim a live TTL
beyond the windows this job enforces. Every run reports per-class metrics.
The `retention_run` event's `attendance_raw_deleted` field counts age-based
session deletions in execute mode and candidates in dry-run mode, without
logging session identifiers.
Partial runs (deferred/overdue deletions, failed guild purges) surface as
warnings and stay retryable. The existing `presence_probe`, funnel `events` and
`operational_audit_log` cutoffs are evaluated at each successful run; scheduling
or database failures can retain those rows beyond their nominal windows until a
later successful run. The cadence headroom below is specific to `event_store`.

The authenticated erasure intake (`two-bot-cutover::deletion_intake`) is wired
through `/privacy delete`, `/privacy deletion-status` and `/privacy deletion-receipt`.
The handler derives the guild from `interaction.guild_id` and the requester from
`actor_id(interaction)`; no command accepts a target member. Requests bind to
that pair and the interaction id. Fresh requests acknowledge as pending;
idempotent retries reuse the request without queueing it again and direct the
member to status rather than claiming a new pending queue. Requests persist to
the same deletion-request ledger the scheduler drains — never the narrower opt-out
purge. Status and completion-receipt reads use the same authenticated pair plus
the request id, without the interaction token. Receipts name the erasable rows
in the member erasure plan, including saved music favorites, naming preferences
and requested plays. They disclose the retained `retention_deletion_requests`
request/receipt ledger, `privacy_opt_out_audit (member_id, actor)`, and any
guild-scoped music digest and cutoff separately. The guild-purge queue has its
own lifecycle. When the database is behind the binary (an unapplied migration or grant),
the gateway acks dispatches whose queue write hits the schema gap instead of
crash-looping, with one exception: a missing grant (`42501`) on an available
rejoin holds the cursor (the gateway fails the dispatch and replays it) until
the ACL plan is applied, because the queue may hold a pending purge for that
guild (a human member removal holds it too, for its music purge, but only
while `TWO_MUSIC_ENABLED=1` or the staging dry-run `TWO_MUSIC=1`). A missing
queue table (`42P01`) on a rejoin is still skipped — an absent
table holds nothing to cancel — and
a skipped true guild removal is logged at error level with the guild id
(`retention purge skipped; schema gap, operator replay required`), increments
the pollable `retention_replay_needed` counter on `/metrics`
(`two_bot_retention_replay_needed_total`), and must be replayed by the
Operator once the migration lands — a nonzero counter means at least one
skip since the last restart and is only an early hint: the counter resets
on process restart and carries no guild id, so the error log line
(`operator replay required`) stays the source of truth for which guilds to
replay. Always search that line over the whole schema-gap window, then run
the same insert the live path runs:
`INSERT INTO retention_guild_purge_queue (guild_id)
VALUES ('<guild id>') ON CONFLICT (guild_id) DO NOTHING;`
Conditional: replay only if no `GUILD_CREATE` for that guild was acked after
the `operator replay required` line — a later `retention lifecycle skipped;
schema gap, nothing to cancel` warn for the same guild means it rejoined, so
skip the insert while the guild is live (replaying it would queue a live guild
for the next `execute` run). Run the default dry run first and confirm the
guild is still gone before executing.

The retention job expires `event_store` captures by their stored
`event_time`. Raw captures move from 30 days to 13 calendar months. Cached
Discord audit entries move from 45 days to two calendar years. Individual
reactions and poll votes move from 90 days to 25 calendar months. REST
snapshots use observation time, except for cached audit entries, which use
Discord's entry time. With v12 inactive, the lifecycle selects rows at or
before `next_sweep_deadline - retention_window` (inclusive UTC), up to one
cadence early. Active v12 sweeps keep the legacy cohort's cadence headroom
and use strict calendar cutoffs at sweep time for the new window.

With `V12_EFFECTIVE_AT` missing, invalid, or in the future, the legacy rules
apply. Once active, rows expire past their new window or, for pre-cutover
records, their old window. Periods use UTC calendar months. Replays use the
original capture time. Operational Discord audit entries use the earlier of
occurrence and insertion for cohort. Voice join, leave and move audit entries
collected before the cutover, or while it is inactive, expire after 30 days like
raw voice records. Other operational log kinds keep 45 days.

Once v12 takes effect, moderation history expires after three calendar years.
The sweep preserves active enforcement and recovery guards and processes up
to 500 rows per table per tick. The bot database has no dedicated report,
join-attempt, or member-data access log tables.

Execute drains up to six independently committed batches of 10,000 rows
per tick across all classes, oldest `event_time` first, after member
deletion and guild purge. The ceiling is 60,000 rows per tick or 5.76 million
per day at the scheduled cadence. Dry run reports the full eligible
backlog, and execute logs `retention_raw_expiry_batch_limit_reached` if
every batch fills. Failed batches roll back and retry on a later tick.
Earlier commits in a failed tick appear in its per-batch logs. The
`analytics_raw_deleted` field counts raw captures outside the separately
reported presence, voice and audit classes, plus expired poll votes.

The guild-scoped erasure manifest covers all four raw identity columns,
including those on live audit entries and audit snapshots. Anonymous rows expire by age
and can also be purged for a departed guild. Capture stores IDs, timestamps
and enums. See the [event-store wiring note](event-store.md) for each
slice's data limits and backfill rules.

The manifest explicitly retains these control-plane records:

| Record/columns | Reason and operator follow-up |
| --- | --- |
| `guild_settings.updated_by`, `value` | Active configuration and its attribution, including staff/raid/test actor-ID lists. Blindly removing a policy can weaken or broaden safety/permission gates. Use a separate reviewed configuration change if an ID must leave policy. |
| `guild_settings_audit.actor`, `old_value`, `new_value` | Immutable configuration history; the database refuses DELETE, UPDATE and TRUNCATE, even a zero-row DELETE. No trigger disabling or audit bypass is permitted. IDs in prior/current policy remain here. |
| `audit_kill_switch.engaged_by` | Global incident-control attribution, with no guild scope. Member erasure never disengages or rewrites the halt. |
| `member_erasure_audit.actor` | Minimal operator accountability, retained independently of member activity. It is not the erased subject field. A rollback import compares the times to see if a database is from before an erasure, see [Members who were erased or opted out](rollback-delta.md#members-who-were-erased-or-opted-out). |
| `admin_api_tokens.holder_id`, `issued_by` | Named human/AI credential principal (which may identify a member) and issuing-operator attribution. Guild-local activity erasure must not rewrite holders or silently change cross-guild grants. Separate authorized credential revocation/retention disposition is required. |
| `privacy_opt_outs` (guild, member, time) | Guild-scoped opt-out suppression tombstone. Deleting it would silently resume per-user persistence the member refused. Retained until the member opts back in; member erasure never removes suppression. A rollback import ends it only if the live database shows that the member opted back in, see [Members who opted in again](rollback-delta.md#members-who-opted-in-again). |
| `privacy_opt_out_audit` (scope, actor, time) | One receipt row per opt-out/purge, same accountability class as `member_erasure_audit`. The subject appears only in the scope columns, never in the actor label. A rollback import reads it to keep a member's purged rows out, see [Members who were erased or opted out](rollback-delta.md#members-who-were-erased-or-opted-out). |
| `steam_member_erasure_fences` (guild, digest, cutoff) | The bot retains a guild-scoped digest and cutoff to prevent an erased Steam link and its games from returning from an old web snapshot. The digest remains identifiable given the member ID. A newly linked, opted-in account can return after the cutoff. A rollback import reads the same digest and cutoff to keep the erased rows out, see [Members who were erased or opted out](rollback-delta.md#members-who-were-erased-or-opted-out). |
| `music_member_erasure_fences` (guild, digest, cutoff) | The fence prevents delayed writes or stale picks from using erased music data. The digest remains identifiable given the member ID. A departed guild's purge waits for all pending member deletions to complete, then removes the fence. If music is permanently decommissioned in an active guild, purge the fence after retiring its replay and restore paths. |
| `guild_analytics_settings` | Per-guild ingestion switches (presence/activity/voice). Guild configuration, not member activity; no member IDs stored. |
| `event_social_deliveries` | Public website event key, retry timestamp and pending public promotion copy. No member fields or Discord IDs. The bot clears the copy on delivery and retains the key for deduplication. |
| `moderation_idempotency` rows with `done` / `operator_released` | Indefinite replay fence for an uncertain Discord mutation. It retains the guild-scoped caller key, which may itself be a member snowflake and therefore remains as identity-bearing data, plus action, fixed `claim_token` and `request_hash` markers, generic result and timestamps. The obsolete ownership token and actor-derived request hash are replaced, and the original hash is redacted from inspection/audit snapshots. |

A temporary ban that has not ended is one more exception, and it does end: see
[What is stored](#what-is-stored).

These exceptions in the table currently have **no enforced expiry**. This CLI is not a claim
that all personal data is gone. A request involving retained policy/audit data
needs a separate security/privacy disposition, not a silent exception or bypass.
Guild-local erasure also does not delete NULL-guild internal records, global
hashed nonce/event replay guards, other-guild activity, existing backups,
external logs, or Discord messages/attachments.

## Guild analytics toggles

Operators can disable analytics ingestion per guild and per family with one
row in `guild_analytics_settings` (see the `analytics_settings` /
`set_analytics_settings` service calls). A guild with no row has every
category enabled, matching the behavior from before the toggles existed.
Each switch is independent: disabling presence never touches activity or
voice.

| Family | Switch | Gated event types |
| --- | --- | --- |
| Presence | `presence_enabled` | `presence_update` |
| Activity | `activity_enabled` | `first/second/third_message`, community `message_created` facts, [live channel activity](event-store.md#live-channel-activity) |
| Voice | `voice_enabled` | `voice_session_start/end`, `first_voice_session`, community `voice_session_started/ended` facts |

Every other event type still persists: joins, leaves, gate clears,
onboarding prompts, invite clicks and routing rows serve
safety/moderation and onboarding delivery, not analytics. Membership
lifecycle rows in particular stay unconditional, so a disabled analytics
category can never blind moderation to a join or a leave. Presence updates
already have no durable funnel effect at the gateway (they feed only
in-memory voice-room name facts); the presence switch additionally drops
any `presence_update` row a backfill or replay would otherwise write.

Gated seams: the cutover event writer (`record_event`, with `record_earliest`
and the backfill/community replays that call them), the runtime funnel
store, the gateway batch commit, the community-facts writer (`record_fact`,
including the leveling-runtime flush and the RSVP host check-in, which is
suppression-only like other lifecycle facts), invite snapshots (suppressed
inviters keep the aggregate use count with a blanked inviter field, in the
standalone capture's counter baseline and the backfill baseline alike, which
share one writer), the onboarding writers (including the prompt guard, which
re-gates before the insert for opt-outs that land while the welcome is in
flight), `touch_activity` / `mark_bot`, and the inactivity sweep (suppression-only:
a suppressed pair is skipped inside the per-member transaction, so the sweep
never recreates the purged `member_inactive` row), XP awards and seasonal
decay, Voice Seeding credit and badges, lobby card reservations, event voice
presence and attendance, and the MEE6 XP import. Every gated writer serializes
with concurrent opt-outs (a shared table lock or the pair's advisory lock, so
a write that passes the gate can never land after the purge), and
`member_join` rows strip a suppressed inviter's `inviterId` from metadata while keeping the joiner's
own row. Gateway activity timestamps carry their originating family
(message/activity versus voice) through the timestamp buffer, and the
batch commit applies the matching guild toggle inside the same
transaction before the monotonic `last_active_at` upsert, so a disabled
family's touch creates or advances nothing and a newer disabled stamp
can never replace the allowed family's timestamp; the runtime funnel
store's `touch_activity` honors the same toggle. The standalone
`cutover::db::{touch_activity, mark_bot}` helpers and the backfill
binaries that call them stay suppression-only (they carry no family
signal), which is the remaining residual for a follow-up, not silent
per-user analytics. Duplicate
reconfirmations for suppressed pairs advance nothing: the gate runs before
the observation-maximum path too.

Backups follow the existing [backup runbook](backup.md): retention is measured
in retained snapshots (default 14 newest), **not 14 days**. Historical snapshots
can contain erased records. Restrict backup access and prevent reintroduction
through a restore: repeat the later erasures and opt-outs before the gateway starts
and before opening restored data to users. `two-bot repeat-privacy` repeats the
opt-outs and the `/privacy delete` requests, and keeps each member's latest choice. If
an opt-out was asked for again on the restored database, it stays.
It only reads the database that was in use until the restore, within the retention
that this database already has, and prints totals without IDs. Repeat operator
erasures by hand from the authorized requests, because the erasure receipt
deliberately does not retain a subject list. If the evidence is gone, keep the
restored data offline, or exclude it and start clean. The steps are in
[Restored databases](onboarding-operator-guide.md#restored-databases). A
[rollback import](rollback-delta.md#members-who-were-erased-or-opted-out) repeats all
that the live database shows about members, also the operator erasures, so do not run them again. If
that import is refused, [restore again](rollback-delta.md#if-the-import-is-refused).
Backup destruction/rotation or a new retention policy is not authorized by this CLI.

Logical bot archives exclude favorites, naming preferences, play history and private playlists. From v22 they
store the last id issued for a favorite and for a playlist, which names no member or song. A logical
restore clears those tables and merges the music fences, keeping the latest
cutoff for each guild/member digest. Before reopening a restored database to
music, verify its cutoffs include erasures after the recovery point and retire
in-flight picks from the old database. Provider snapshots can include the
music rows and require the same erasure reconciliation before use.

## Procedure

1. Verify an authorized member request, guild and exact Discord snowflake. Use an
   approved operator database identity with the required read/delete/lock rights
   and receipt-insert access. The command uses only `TWO_DATABASE_URL`; it never
   falls back to another credential or applies migrations. Provision migration
   `0410_member_erasure_audit.sql` through the normal reviewed migration process.
2. Pause the guild's ingestion, command/internal-action workers and replay queues
   through the existing operational procedure. Erasure is not a suppression or
   opt-out tombstone: live activity/backfills/replays can recreate data after
   commit. From what it missed in the pause, the gateway itself records nobody who is
   not on record as a member. That includes an erased member who had opted out, see
   [Queued messages and `erase-member`](onboarding-operator-guide.md#queued-messages-and-erase-member).
   Resolve matching pending/unknown action intents through their existing
   reconciliation path first; never relabel them completed just to run erasure.
3. Dry run with the authorized database binding already supplied securely:

   ```sh
   two-bot erase-member --guild <guild-id> --user <member-id>
   ```

   Output is `table<TAB>count`, then `DRY RUN: no changes`. No audit row is written.
   Review counts and collateral scope: deleting a creator's LFG post also removes
   its roles and all associated signups; deleting a creator's feed removes its
   deliveries. Another member's unrelated post/feed/activity is preserved. A
   serialized row mentioning the subject is removed even if its main actor is
   someone else. Counts include these child rows explicitly, not hidden cascades.
4. After the deletion authorization and count review, set `TWO_ERASURE_ACTOR` to
   the accountable operator identity (nonempty, at most 128 characters, no control
   characters; never put a secret or the subject's content there), then run:

   ```sh
   two-bot erase-member --guild <guild-id> --user <member-id> --execute
   ```

   Exit 0 plus `ERASURE COMMITTED` is success. Argument refusal is exit 2;
   connection/transaction failure is exit 1 with redacted details. Any SQL,
   schema-coverage, replay-guard, count or receipt failure rolls back all deletions.
   A commit transport error has an uncertain outcome: inspect a fresh dry run
   before retrying; do not infer rollback solely from a failed client response.
5. A fresh dry run must report zero in every covered table. A second execute also
   reports zero and exits 0 (and writes its own minimal operator receipt).
   Resume ingestion only after deciding whether future activity is authorized.

Dry run uses one read-only repeatable-read snapshot. Execute locks the covered
and receipt tables in a consistent order before counting and deleting in **one
transaction**, with a 5-second lock timeout and 15-second statement timeout.
Execute reports the same per-table counts as dry run when no data changed between
runs; there is no cross-process snapshot guarantee. Locks briefly affect unrelated
guilds sharing these tables. Maintenance/quiescence is required, not a licence to
run a disruptive command against an active production service.

### Erasure receipt and output privacy

The transaction inserts exactly **operator actor + database timestamp** into
`member_erasure_audit`. There is no subject ID/hash, guild, request key, content,
counts, or reason in that table. stdout contains table names/counts only; errors
never print SQL, IDs or database URLs. The actor value is operator-supplied
attribution, not independently authenticated by this command; access control is
provided by the approved execution and database identity. Do not put subject IDs
in the actor label or capture credential-bearing environment variables.

## Coverage regression and acceptance tests

The integration suite applies **all** embedded migrations to its own disposable
database through `two-bot-testsupport`, then checks PostgreSQL's catalog.
Member/user names (including new `*_user_id`/`*_member_id` columns), legacy actor,
inviter/target aliases and `*_by` attribution require a manifest entry or a
nonempty, column-specific retention reason. Stale entries also fail. Both runtime
modes refuse incomplete coverage, including ungranted relations in the active
schema. The naming check covers columns. Identity in JSON or prose needs review.

Fixtures seed two members in two guilds across every deletion-plan table and seed
retained settings/audit/control records. Tests prove equal dry/execute counts,
byte-equivalent unrelated survivors, no covered remaining references, idempotence,
minimal receipts, nested inviter/session identifiers, explicit child counts,
refusal of unresolved side-effect guards, and full rollback on a late receipt
failure. A synthetic migration adding a recipient/observer `*_user_id` is a
negative coverage probe. CI's existing workspace integration step runs this suite
with its ephemeral Postgres service; configured test DB errors never silently skip.

On the controller, use the approved cache wrapper (never direct compiling Cargo):

```sh
TWO_TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/two_bot_test_ci \
  python3 scripts/cargo_cache.py run -- test -p two-bot-cutover --test member_erasure
TWO_TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/two_bot_test_ci \
  python3 scripts/cargo_cache.py run -- test -p two-bot-cutover --test privacy_opt_out
TWO_TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/two_bot_test_ci \
  python3 scripts/cargo_cache.py run -- test -p two-bot-cutover --test privacy_service
python3 scripts/cargo_cache.py run -- test -p two-bot --bin two-bot erasure_cli
cargo fmt --all -- --check
```

The `privacy_opt_out` suite is the failing-first acceptance contract for
opt-out purge plus suppression plus toggles plus the audit receipt; the
`privacy_service` suite covers the `opt_out_member` / `opt_back_in` /
analytics-settings service calls. Neither suite may be edited to make the
implementation pass: fix the implementation instead.

The bootstrap database must already exist; the fixture creates/drops only its own
unique test database. Never use a staging/production binding for these tests.

## Private Steam activity import

Keep the importer off in production until Privacy v10 or later carries the Steam-join wording.
The private import covers opted-in links, games and playtime. It excludes wishlists, achievements and Steam friends.

- `TWO_BOT_STEAM_IMPORT_ENABLED=true` arms the daily job and manual import. Unset means off.
- `TWO_BOT_STEAM_SOURCE_DATABASE_URL` is a Worker secret for `two_bot_reader` with verified TLS.
- `TWO_BOT_STEAM_SOURCE_GUILD_ID` identifies the web guild and must match `GUILD_ID`.
- `TWO_BOT_STEAM_IMPORT_HOUR_UTC` is the hour (0–23) three hours after the web sync starts.

Apply the bot migration and grants before enabling. Use `two-bot steam-import run-once` with the same bindings to refresh now.
Refresh requires a guild membership projection, no queued purge, and version `1.0` of `bot_v1`.
A successful refresh removes missing rows. Opt-out and erasure prevent stale copies from returning.
The web link date is immutable for each link, and both database clocks must agree for cutoff comparisons.
Readiness reports the registered job's latest outcome. Failed imports also write a warning.

Run the [private rollup query](../sql/steam_activity_rollup.sql) on PostgreSQL 16 or later with the guild as `$1` and a Steam app ID or NULL as `$2`.
An app ID returns that game's totals and per-member rows. NULL returns per-game totals.
Discord figures use 14 days of presence and completed voice sessions with explicit known starts and whole-second durations.
Discord playing counts cover any observed game. Recent Steam minutes reflect the last web sync.
