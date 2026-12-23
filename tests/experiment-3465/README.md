# Crash recovery (#3465)

Can TWO Bot stop at any instruction without losing work or doing it twice?

**Verdict: a smaller proven gain.** Twelve jobs were killed at every save and every Discord change. Work that ended lost or wrong fell from 83 of 222 runs (37%) to 26 of 244 (11%). Nothing was done twice. Four jobs still lose work or leave it wrong at some points, and each has an issue.

The kills also found a bug that needs no crash: **giveaway winners were never posted**. The edit of the giveaway message kept the shared send lane for a minute, so the winners post right after it was refused, on every attempt.

## Results

One kill per run, then four restarts. Both versions ran the same test code, database and settings. "Before" is the product code of main `8110ad0bb`.

| Job | Before | After |
| --- | --- | --- |
| Giveaway: create | 8 once, 5 unsaved, 5 held, **4 wrong** | 12 once, 5 unsaved, 5 held |
| Giveaway: draw and announce | **34 lost** | 34 once |
| Giveaway: announce 100 winners | **14 lost** | 32 once |
| LFG: create | 4 once, 7 unsaved, **5 lost, 4 wrong** | 8 once, 8 unsaved, **4 lost** |
| LFG: join | 2 once, 3 unsaved, **7 wrong** | 4 once, 3 unsaved, **7 wrong** |
| LFG: close | 11 once, 3 unsaved | 13 once, 3 unsaved |
| Level-up role | 11 once, **11 lost** | 11 once, **11 lost** |
| Go-live post | 10 once, **4 lost** | 10 once, **4 lost** |
| Scheduled message, once | 14 once, 4 held | 14 once, 4 held |
| Scheduled message, hourly | 10 once, 8 held | 10 once, 8 held |
| Event reminder | 11 once, 5 held | 11 once, 5 held |
| Feed item | 13 once, 5 held | 14 once, 4 held |

| All runs | Before (222) | After (244) | Change |
| --- | ---: | ---: | ---: |
| Done once | 94 (42%) | 173 (71%) | +29 points |
| Unsaved: stopped before the request was saved | 18 (8%) | 19 (8%) | none |
| Held: not done, and staff can see it | 27 (12%) | 26 (11%) | -2 points |
| **Lost:** not done, and nothing says so | 68 (31%) | 19 (8%) | -23 points |
| **Wrong:** done, but something wrong stays | 15 (7%) | 7 (3%) | -4 points |
| **Repeated** | 0 | 0 | none |

The fixed code has more runs because it makes more changes, and each change adds two kill points. The first two runs of every job have no kill: a clean run, and a run where another job was killed while it held the send lane.

**Variation: none.** Each version ran at least four times, and at least once with the fake Discord returning `nonce` in channel history. CI got the same counts for the fixed version on another machine. Every run ended the same, except that "LFG: create" before the fix has 0 wrong instead of 4 when history returns the nonce. After the fix that no longer matters.

**Two kills.** The recovery was then killed too, at each of its own changes. This gives a job with a long recovery many more runs, so compare the counts within a job, in [`double-kill.tsv`](double-kill.tsv). Lost or wrong fell from 2,828 of 5,428 runs to 230 of 5,324. Nothing was repeated. All 2,244 giveaway draws and announcements ended done once. The 230 are the same three jobs that lose work after one kill.

**Can it see a repeat?** Before the fix there are none to see, because no winners were posted. With the send lane freed but without the new check for earlier winners posts, 4 of 34 draws and 10 of 26 announcements of 100 winners were repeated. To see it, set `sent` to `0` in `announce` in `crates/discord/src/giveaway.rs`.

## How it works

The job runs in its own process, which gets a real `SIGKILL`. It can reach PostgreSQL and a fake Discord only through sockets that the test owns. For every `INSERT`, `UPDATE`, `DELETE` and `COMMIT`, and every Discord call that changes something, there is one kill just before it and one just after it, when the reply is lost. A kill between two changes leaves the same saved and visible state as one of those, so for a job that does one thing at a time this covers every instruction.

Then the bot starts again four times: 5 seconds after the kill, a minute after that, then 10 minutes and an hour. The test moves saved times back instead of waiting.

`before/` and `after/` hold one line per run with one kill.

## Run it

You need Linux user namespaces, PostgreSQL 18 programs in `/usr/lib/postgresql/18/bin`, and `127.0.0.2 agent-testdb` in `/etc/hosts`. The run has no outside network and uses made-up data.

```sh
# after
tests/experiment-3465/run.sh /tmp/after

# before
git checkout e887720f2 -- crates/discord/src crates/bot/src/feed_jobs.rs
rm crates/discord/src/giveaway/own_messages.rs
tests/experiment-3465/run.sh /tmp/before
git checkout HEAD -- crates/discord/src crates/bot/src/feed_jobs.rs
```

`CRASH_HISTORY_NONCE=1` returns the nonce in history. `CRASH_TWICE=1` also kills the recovery at each of its own changes. A job name as the second argument runs only that job. CI runs the same tests in `crates/discord/tests/crash_recovery.rs` and `crates/bot/src/crash_recovery_tests.rs`, and always kills the recovery of "LFG: close" too.

## Still open

- **#3497:** level roles, ticket calls and one message edit keep the send lane for a minute. `release-send-lane.patch` fixes it. It was tested here, but it waits for #3486 and #3489, which change the same files.
- **#3498:** a restart during a level-up skips the role until the next level. It waits for #3451.
- **#3499:** what to do with a post that was saved but never sent. Today it is dropped or held, never sent again. That is a choice for the owner.

## Not tested

- **Jobs:** tickets, self roles, sticky messages, moderation, automod, channel changes, the audit mirror, scheduled unbans, voice rooms, website actions, event RSVPs and music. Onboarding at a restart is in #3486.
- **Queues kept only in memory:** channel activity (up to 2,176 rows) and captured events (up to 2,304). A kill drops what they hold.
- **Two jobs changing the same thing at the same moment.** The kills cover one job at a time.
- **PostgreSQL itself crashing, or power loss.** The database keeps running, and the test turns `fsync` off.
- **A server clock that jumps.**

## What Discord leaves open

- **A request can still arrive after the kill.** The fake Discord either has it or doesn't when the process dies. A real one can accept it seconds later. The check for earlier winners posts waits about a minute, the one for a new giveaway two and the one for LFG five.
- **The nonce window is not documented.** Discord says "the past few minutes". The fake uses three.
- **Discord doesn't say whether channel history returns the nonce.** The fix looks for the button, menu or text instead.
- **Without Read Message History, Discord returns an empty list, not an error.** The bot then thinks its message is missing. After a restart, winners can be posted twice in such a channel.
- **The bot looks back over at most 1,000 messages.** In a busier channel it can miss its own.
