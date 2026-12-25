# Member count

A private count of who would be a Member by shared voice time. It changes no role,
sends no message and writes nothing. Awards do not exist yet.

## Switch

`TWO_MEMBER_COUNT=1` in the Worker environment, then a restart. Any other value is off.
It works in the home guild only. While it is off there is no job, no in-memory tally and
no `member_count` field. To turn it off, remove the variable and restart.

## Rule

30 minutes of shared voice on each of 3 different dates in Chicago. This is
provisional, so 10 and 60 minutes are counted beside it. The dates do not have to be in
a row. Retention decides how far back they can be.

Time counts while at least one other person who counts is in the same room. Overlaps
count once. These do not count, for themselves or as company for others:

- bots, known raid accounts and the configured automation, raid, staging and test actors;
- members who opted out of tracking, the leaderboard or the lobby card;
- members whose deletion is pending, and anything from before a finished one;
- time in the current AFK room. If that room is not known, there is no count.

Someone who has left the server is still company for the past, but is not counted.

A session counts only when its start and its end were both seen and name each other. A
restart, deploy or reconnect during a session loses that session, so the count can be too
low. Only the AFK room of today is left out, not one that was used before it.

## Where to read it

`member_count` in the bearer-gated `GET /ops/summary`. It is not on `/readyz` or
`/health`, and the bot does not log it. The job runs every 10 minutes and the first pass after a
start usually says `afk_unverified`, because the guild has not arrived yet.

| Field | Meaning |
| --- | --- |
| `status` | `ready`, `waiting` (no finished pass, or the last one failed), `withheld` (voice analytics off or a guild purge queued), `afk_unverified` |
| `thresholds` | People who reached each threshold. `by_role` compares them with the Member role: `reached_not_member` would be added, `member_not_reached` are Members today who keep the role |
| `roles_fresh` | `false` when the last role read is over 30 minutes old. Then there is no `by_role` |
| `capture` | Human voice boundaries of the last day, or since the start: `received` from Discord, `saved` in `events`, and `paired` into a session. The last minute is left out. `since_ms` is where it starts; it moves up if there were more than 50,000 boundaries in a day. Boundaries from before it are not compared |
| `clean_days` | Always `null`. Nothing proves yet that a day without voice was fully watched |
| `afk` | `excluded`, `none` or `unverified` |
| `readiness` | Whether the Member role can be given: it exists and is not managed, the bot's highest role is above it, and the bot has Manage Roles or Administrator |

`capture.verdict` separates silence from a fault:

- `nothing_received`: no one joined, left or moved. This is not proof that capture works.
- `all_saved`: every received boundary has a row of its own in `events`, in the room that
  the bot saw. If somebody starts a second bot by hand, that one can have saved it, with a
  time up to 5 seconds away. A row that only the second bot got can hide a loss that close
  to it. A deploy never runs two bots: it stops the old one before it starts the new one.
- `some_missing` or `none_saved`: Discord sent boundaries that are not in `events`.
  Treat this as a capture fault.
- `unclear`: no row is missing for sure, but someone's first voice frame came before the
  full list of the server. The bot did not see where they were until then, so the end of
  their visit can be in the wrong room, or missing without a sign. This happens if someone
  joins, leaves, moves or mutes during a restart. It lasts until that frame is a day old,
  or until the next restart. If that frame can be a mute, it is not in the numbers. If it
  is a leave, it counts as saved with a leave row of any room.

A session that is still open is saved but not yet paired.

The verdict is shown even when the numbers are hidden, so that a fault is visible on a
quiet day. Someone who knows that one person was in voice then learns whether that
person's joins and leaves were saved, and nothing else.

`null` in place of a number means that it would describe 1 to 4 people, or that it could
be subtracted from another number to do so. Two reports from different times can still be compared, so
keep them private.
