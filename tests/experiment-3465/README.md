# Crash recovery (#3465)

Can TWO Bot stop at any instruction without losing work or doing it twice?

**Verdict: a small proven gain.** Twelve jobs were killed at every save and every Discord change. Work that ended lost or wrong fell from 35 of 242 runs (14%) to 26 of 246 (11%). Nothing was done twice. Four jobs still lose work or leave it wrong at some points, and each has an issue.

The first kills also found that **giveaway winners were never posted**, without any crash. #3514 fixed that first, so "before" and "after" both have that fix. Winners are not lost or repeated in either.

## Results

One kill per run, then four restarts. Both versions ran the same test code, database and settings. "Before" is the product code of main `0c496076e`.

| Job | Before | After |
| --- | --- | --- |
| Giveaway: create | 8 once, 5 unsaved, 5 held, **4 wrong** | 12 once, 5 unsaved, 5 held |
| Giveaway: draw and announce | 36 once | 36 once |
| Giveaway: announce 100 winners | 32 once | 32 once |
| LFG: create | 4 once, 7 unsaved, **5 lost, 4 wrong** | 8 once, 8 unsaved, **4 lost** |
| LFG: join | 2 once, 3 unsaved, **7 wrong** | 4 once, 3 unsaved, **7 wrong** |
| LFG: close | 11 once, 3 unsaved | 13 once, 3 unsaved |
| Level-up role | 11 once, **11 lost** | 11 once, **11 lost** |
| Go-live post | 10 once, **4 lost** | 10 once, **4 lost** |
| Scheduled message, once | 14 once, 4 held | 14 once, 4 held |
| Scheduled message, hourly | 10 once, 8 held | 10 once, 8 held |
| Event reminder | 11 once, 5 held | 11 once, 5 held |
| Feed item | 13 once, 5 held | 14 once, 4 held |

| All runs | Before (242) | After (246) | Change |
| --- | ---: | ---: | ---: |
| Done once | 162 (67%) | 175 (71%) | +4 points |
| Unsaved: stopped before the request was saved | 18 (7%) | 19 (8%) | none |
| Held: not done, and staff can see it | 27 (11%) | 26 (11%) | none |
| **Lost:** not done, and nothing says so | 20 (8%) | 19 (8%) | none |
| **Wrong:** done, but something wrong stays | 15 (6%) | 7 (3%) | -3 points |
| **Repeated** | 0 | 0 | none |

The fixed code has more runs because it makes more changes, and each change adds two kill points. The first two runs of every job have no kill: a clean run, and a run where another job was killed while it held the send lane.

A giveaway counts as held only when the runbook's own SQL lists it, its release step changes that one row, and the bot then posts every missing winner once and saves the receipt. A missing winner without that is lost.

**Variation: none.** Each version ran twice, and every run ended the same. The fixed version also ended the same with the fake Discord returning `nonce` in channel history.

**Two kills.** The recovery was then killed too, at each of its own changes. This gives a job with a long recovery many more runs, so compare the counts within a job, in [`double-kill.tsv`](double-kill.tsv). Lost or wrong fell from 328 of 4,964 runs to 230 of 5,116. Nothing was repeated. Of the 2,036 winners runs, 1,420 ended done once and 616 held for staff. The 230 are the same three jobs that lose work after one kill.

**When the bot may not read the channel.** `CRASH_HISTORY=empty` is a bot without Read Message History and `denied` one without View Channel. Nothing was repeated, also with two kills. The bot can't find its own message then, so 4 giveaway and 4 LFG posts end wrong again, as before the fix: the post is there and its button or menu refuses everyone. The runbook says what staff do about the giveaway. Winners don't depend on the history.

**When the search for a giveaway's message is disturbed.** The kill runs don't cover this. `giveaway_recovery_pins.rs` and `giveaway_global_limit_pins.rs` in `crates/discord/tests` do. After a 503 or a rate limit, the job reports the failure and a later search finds the message. A failed search, or a limit on one channel, costs no giveaway in another channel its countdown edit. A message found during a pause is attached after the resume. When the giveaway is cancelled or drawn during the search, the bot turns the button off.

**A slow reply can cost a click.** The bot makes one Discord call at a time, and a click waits 2.5 seconds for its turn. While a slower reply is on its way, the click gets no answer and is not counted, so the member has to click again. Any slow read does the same, on main too, and nothing here fixes it.

**A click while the countdown job works.** The job lets a waiting click go first after each edit, before each page of a search and before it turns off the button of an ended giveaway. Tests in `giveaway_recovery_pins.rs` click once while Discord takes 1.5 seconds for each reply. The click is answered in time and counted once. Every giveaway still gets its edit, also after an edit that Discord refused, and the search goes on, at the latest in the next round.

**When the restart comes ten minutes late.** Discord no longer recognizes the nonce of a winners post by then. With `CRASH_LATE=1`, 24 of the 68 winners runs were held for staff and the other 44 were done once. Nothing was lost or repeated.

**Can it see a repeat?** Yes. Give each attempt at a winners post its own nonce, and 4 of 36 draws and 8 of 32 announcements of 100 winners are repeated. To see it, send `&claimed_at.unix_timestamp_nanos().to_string()` instead of `&post_nonce(draw, index)` in `crates/discord/src/giveaway.rs`.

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
git checkout 0512ea4d4 -- crates/discord/src crates/bot/src/feed_jobs.rs
rm crates/discord/src/giveaway/own_messages.rs
tests/experiment-3465/run.sh /tmp/before
git checkout HEAD -- crates/discord/src crates/bot/src/feed_jobs.rs
```

`run.sh` lists the other settings. `CRASH_LATE` is meant for the giveaway jobs, because the event of the reminder job has begun by then. A job name as the second argument runs only that job. CI runs the same tests in `crates/discord/tests/crash_recovery.rs` and `crates/bot/src/crash_recovery_tests.rs`, and always kills the recovery of "LFG: close" too.

## Still open

- **#3497:** level roles and ticket calls keep the send lane for a minute. The public `edit_message_with_components` does too, but nothing in this branch calls it any more. `release-send-lane.patch` fixes all three, and #3523 proposes that fix.
- **#3498:** a restart during a level-up skips the role until the next level. It waits for #3451.
- **#3499:** what to do with a post that was saved but never sent. Today it is dropped or held, never sent again. That is a choice for the owner.

## Not tested

- **Jobs:** tickets, self roles, sticky messages, moderation, automod, channel changes, the audit mirror, scheduled unbans, voice rooms, website actions, event RSVPs and music. Onboarding at a restart is in #3486.
- **Queues kept only in memory:** channel activity (up to 2,176 rows) and captured events (up to 2,304). A kill drops what they hold.
- **Two jobs changing the same thing at the same moment.** The kills cover one job at a time.
- **PostgreSQL itself crashing, or power loss.** The database keeps running, and the test turns `fsync` off.
- **A server clock that jumps.**

## What Discord leaves open

- **A request can still arrive after the kill.** The fake Discord either has it or doesn't when the process dies. A real one can accept it seconds later. The check for a new giveaway waits two minutes and the one for LFG five.
- **The nonce window is not documented.** Discord says "the past few minutes". The fake uses three.
- **Discord doesn't say whether channel history returns the nonce.** The fix looks for the button or menu instead.
- **Without Read Message History, Discord returns an empty list, not an error.** The bot then thinks its message is missing. It leaves the giveaway to staff and closes the LFG post. It never posts a second one.
- **The bot looks back over at most 1,000 messages.** In a busier channel it can miss its own.
