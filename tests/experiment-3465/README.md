# Crash recovery (#3465)

Can TWO Bot stop at any instruction without losing work or doing it twice?

**Not yet, but it loses less than before.** Nothing was done twice in any run. After one kill, the bot no longer leaves the message of a new giveaway or LFG post behind with a button that refuses everyone. Three jobs still lose work at some points: LFG create, the level-up role and the go-live post.

## Results

One kill per run, then four restarts. Both columns ran the same test code, database and settings. "This version" is `79481dd43`, which includes #3697, the fix for "LFG: join". The commit that records these results changes only this file. "Main" is the product code of main `0162cca1a`. Its last four rows, from "Scheduled message, once" down, are from an earlier run on `36aac1601`, which has the same product code.

| Job | Main | This version |
| --- | --- | --- |
| Giveaway: create | 8 once, 5 unsaved, 5 held, **4 wrong** | 12 once, 5 unsaved, 5 held |
| Giveaway: draw and announce | 36 once | 36 once |
| Giveaway: announce 100 winners | 32 once | 32 once |
| Giveaway: ends after 1 minute | 8 once, 5 unsaved, 5 held, **4 wrong** | 12 once, 5 unsaved, 5 held |
| The same, search runs first | 8 once, 5 unsaved, 5 held, **4 wrong** | 12 once, 5 unsaved, 5 held |
| Giveaway: ends after 4 minutes | 8 once, 5 unsaved, 5 held, **4 wrong** | 12 once, 5 unsaved, 5 held |
| The same, search runs first | 8 once, 5 unsaved, 5 held, **4 wrong** | 12 once, 5 unsaved, 5 held |
| Giveaway: staff end it | 8 once, 5 unsaved, 5 held, **4 wrong** | 12 once, 5 unsaved, 5 held |
| Giveaway: staff cancel it | 8 once, 5 unsaved, 5 held, **4 wrong** | 12 once, 5 unsaved, 5 held |
| LFG: create | 4 once, 7 unsaved, **5 lost**, **4 wrong** | 8 once, 8 unsaved, **4 lost** |
| LFG: join | 4 once, 3 unsaved, **7 wrong** | 13 once, 5 unsaved |
| LFG: close | 13 once, 3 unsaved | 13 once, 3 unsaved |
| LFG: time is over | **14 wrong** | 20 once |
| Level-up role | 13 once, **11 lost** | 13 once, **11 lost** |
| Go-live post | 10 once, **4 lost** | 10 once, **4 lost** |
| Scheduled message, once | 14 once, 4 held | 14 once, 4 held |
| Scheduled message, hourly | 10 once, 8 held | 10 once, 8 held |
| Event reminder | 11 once, 5 held | 11 once, 5 held |
| Feed item | 13 once, 5 held | 14 once, 4 held |

- **Once:** done, and nothing wrong stays.
- **Unsaved:** stopped before the request was saved. The member sees no answer and can ask again.
- **Held:** not done, and staff can see it. A giveaway counts only when the runbook's own SQL lists it, its release step changes that one row, and the bot then posts every missing winner once.
- **Lost:** not done, and nothing says so.
- **Wrong:** done, but something wrong stays.

The six jobs from "ends after 1 minute" to "staff cancel it" lose the message of a giveaway in the same way as "create". So don't add all rows up to a rate of failure. In the other 13 jobs, 49 of 262 runs end lost or wrong on main and 19 of 272 here.

Other settings, for the jobs that they change:

- **Two kills.** The recovery is killed too, at each of its own changes. Nothing was repeated. "LFG: create" lost 36 of 112 runs, all of them posts that were never sent. "Staff cancel it" ended wrong in 40 of 884 runs. The giveaway is cancelled, but its button stays on, because nothing repeats the edit of a cancel. The LFG jobs and "Giveaway: create", "draw and announce" and "staff cancel it" ran on `79481dd43`. The other jobs last ran with two kills on an earlier commit of this branch.
- **A restart ten minutes late.** Discord no longer recognizes the nonce of a winners post by then. 24 of the 68 winners runs were held for staff and 44 were done once.
- **A hidden channel history.** A bot without Read Message History or View Channel can't find its own message. The button or menu of a lost message then refuses everyone, as on main. Nothing was repeated.

The 13 giveaway and LFG jobs with one kill, on the same two commits. Every setting ran on both, and no kill point ends worse here than on main. Without Read Message History and without View Channel gave the same counts.

| Runs that end lost or wrong | Main, either way | Here, history readable | Here, history hidden |
| --- | ---: | ---: | ---: |
| Giveaway: create, and each of the six jobs like it | 4 of 22 | 0 of 22 | 4 of 22 |
| Giveaway: draw, and 100 winners | 0 of 68 | 0 of 68 | 0 of 68 |
| LFG: create | 9 of 20 | 4 of 20 | 8 of 20 |
| LFG: join | 7 of 14 | 0 of 18 | 0 of 18 |
| LFG: close | 0 of 16 | 0 of 16 | 0 of 16 |
| LFG: time is over | 14 of 14 | 0 of 20 | 10 of 10 |

The first measurements, from 23 December and older code, are in the [version of `8f279cb54`](https://github.com/TogetherWeOwn/two-bot-next/tree/8f279cb5476a7cf4edaae2171e4a3d1bf41aea43/tests/experiment-3465).

## How it works

The job runs in its own process, which gets a real `SIGKILL`. It can reach PostgreSQL and a fake Discord only through sockets that the test owns. For every `INSERT`, `UPDATE`, `DELETE` and `COMMIT`, and every Discord call that changes something, there is one kill just before it and one just after it, when the reply is lost. A kill between two changes leaves the same saved and visible state as one of those, so for a job that does one thing at a time this covers every instruction. The first two runs of every job have no kill: a clean run, and a run where another job was killed while it held the send lane.

Then the bot starts again four times: 5 seconds after the kill, a minute after that, then 10 minutes and an hour. The test moves saved times back instead of waiting.

**It can see a repeat.** This was measured on an earlier commit of this branch. Give each attempt at a winners post its own nonce, and 4 of 36 draws and 8 of 32 announcements of 100 winners are repeated. To see it, send `&claimed_at.unix_timestamp_nanos().to_string()` instead of `&post_nonce(draw, index)` in `crates/discord/src/giveaway.rs`.

## Run it

You need Linux user namespaces, PostgreSQL 18 programs in `/usr/lib/postgresql/18/bin`, and `127.0.0.2 agent-testdb` in `/etc/hosts`. The run has no outside network and uses made-up data.

```sh
tests/experiment-3465/run.sh /tmp/this-version

git checkout 0162cca1a -- crates/core/src crates/discord/src crates/bot/src/feed_jobs.rs
# feed_jobs.rs also includes the kill tests of the bot
git show HEAD:crates/bot/src/feed_jobs.rs | tail -n 4 >> crates/bot/src/feed_jobs.rs
tests/experiment-3465/run.sh /tmp/main
git checkout HEAD -- crates/core/src crates/discord/src crates/bot/src/feed_jobs.rs
```

`run.sh` lists the other settings. `CRASH_LATE` is meant for the giveaway jobs, because the event of the reminder job has begun by then. A job name as the second argument runs only that job. CI runs the same tests in `crates/discord/tests/crash_recovery.rs` and `crates/bot/src/crash_recovery_tests.rs`, and always kills the recovery of "LFG: close" too.

The kill runs don't cover a search that is disturbed, for example by a 503, a rate limit, an unclear answer or a member's click. The tests `giveaway_recovery_pins`, `giveaway_global_limit_pins`, `lfg_close_repair_pins` and `lfg_unclear_history_pins` do.

## Still open

- **#3498:** a restart during a level-up skips the role until the next level.
- **#3499:** what to do with a post that was saved but never sent. Today it is dropped or held, never sent again. That is a choice for the owner.
- **A click during the countdown edits.** The bot makes one Discord call at a time, and a click waits 2.5 seconds for its turn. If Discord is slow and a round has several countdown edits, the click can get no answer. Main does the same.

## Not tested

- **Jobs:** tickets, self roles, sticky messages, moderation, automod, channel changes, the audit mirror, scheduled unbans, voice rooms, website actions, event RSVPs and music. Onboarding at a restart is in #3486.
- **Queues kept only in memory:** channel activity (up to 2,176 rows) and captured events (up to 2,304). A kill drops what they hold.
- **Two jobs changing the same thing at the same moment.** The kills cover one job at a time.
- **PostgreSQL itself crashing, or power loss.** The database keeps running, and the test turns `fsync` off.
- **A server clock that jumps.**

## What Discord leaves open

- **A request can still arrive after the kill.** The fake Discord either has it or doesn't when the process dies. A real one can accept it seconds later. The check for a new giveaway waits two minutes and the one for LFG five.
- **The nonce window is not documented.** Discord says "the past few minutes". The fake uses three.
- **Discord doesn't say whether channel history returns the nonce.** The search looks for the button or menu instead.
- **Without Read Message History, Discord returns an empty list, not an error.** The bot asks four times in half an hour. Then it leaves the giveaway to staff and closes the LFG post. It never posts a second one.
