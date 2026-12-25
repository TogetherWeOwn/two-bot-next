# Which rules does TWO Bot rely on, and do they hold?

The bot depends on many rules that no type or test states. One example is "a member holds one seat in a group".
This folder names 80 of them for issue #3463 and proves or breaks each one against the real code.

Everything here is synthetic. Nothing here changes the bot, and CI does not run it.

## Result

Main is `0162cca1a`. The first run was on `8110ad0bb`, where 11 rules were broken. Main has fixed 3 since: the
extended giveaway (#3637), the early welcome (#3553) and Winnipeg time (#3547). Winnipeg is now part of the rule for
all 52 time zones.

| Verdict | Rules | What it means |
| --- | ---: | --- |
| Proved for every case | 21 | A model checker or a complete list covers every possible input inside the stated assumptions |
| Holds in every case tried | 48 | All sequences up to a fixed length, or all inputs up to a fixed size |
| Holds in samples | 3 | Races and shuffles, where chance or PostgreSQL picks the order |
| **Broken** | 8 | The bot does something else. A test shows the shortest trace |

[claims.tsv](claims.tsv) has one row per rule with its function, its proof and its bound.
[results.tsv](evidence/results.tsv) has the verdicts and how many cases ran. [traces.txt](evidence/traces.txt) has the
failure message of each broken rule.

The issue asks for every rule. This is a miss on "every". See [Not covered](#not-covered).

## The broken rules

| Rule | What happens today | Shortest trace |
| --- | --- | --- |
| A reminder goes out before each start of an event | After an event moves to next week, its second reminder is never sent | Remind, move the event a week, wait |
| A daily post keeps its time of day | Each run moves the next one later. Three runs that are 10 seconds late end up 30 seconds late | 3 runs |
| A quiet member is flagged once per quiet spell | The member is flagged again every 15 days | 60 days without a message |
| Once a channel is quiet, the sticky is its last message | A message sent soon after a repost stays below the sticky until someone writes again | 2 messages |
| The group card shows every role | The card is cut and drops roles without a note | 70 signups over 20 roles |
| A member who left and came back is reported as present | The leave report counts them as gone | Join, leave, come back |
| A member never waits for the same song twice | With the queue loop on, a song can be added again while it plays, and then it is queued twice | 6 actions |
| A room rename that failed is tried again | The queue swaps the failed rename for a waiting reorder of the same room. The live bot sends renames outside this queue, so members cannot see this today | Rename, reorder, run, fail |

Seven have a fix in an open pull request: #3728, #3675, #3699, #3683, #3676, #3671 and #3701. The daily post follows a
written choice. A comment picks the drift over a burst of late posts, so #3543 asks for a decision.

## Do today's tests notice these?

This comparison ran once, on `8110ad0bb`, and was not repeated on the current main. `slips.tsv`, `compare.tsv`,
`runs.tsv` and `suites.tsv` belong to that commit.

The whole suite passed there, so it noticed none of the 11 rules that were broken.

For 69 of the 70 rules that held, `mutants.py` makes one small slip per rule, such as `>` in place of `>=`. The other
rule, `voice_room_state_stays_valid`, only supports the other room proofs. All slips were written before either side
ran.

| 69 slips | Noticed | Share |
| --- | ---: | ---: |
| Today's suite, as CI runs it | 37 | 54% |
| New checks, as first written | 64 | 93% |
| New checks now | 69 | 100% |

The new checks now notice 32 slips that today's suite misses. That is 86% more than the 37 it notices. As first written
they noticed 27 more in total (73%). They noticed 30 that today's suite misses, and missed 3 that it notices.

- **5 checks changed after the first run.** They had missed their own slip, so they were weaker than their rule. They
  notice it now. The slips are `decay-again`, `room-repair`, `queue-previous`, `game-overlap` and `gift-pause`. Today's
  tests noticed the last three. For the last table row, these 5 slips ran again with the new checks. The other 64 kept
  their first result.
- **The comparison favours the new checks.** Each slip breaks a rule that a new check was written for. The numbers show
  that today's tests leave gaps. They do not show that the new checks are better in general.
- **3 harmless changes** went through the same runs. Neither side noticed any of them.

Both sides ran on the same tree with the same settings:

1. The 72 changes run in 8 groups of 9. No two changes in a group are in the same file. The whole suite and all new
   checks run once per group.
2. Every test that failed runs again with each change alone and with none. A slip counts as noticed when a test fails
   with it and passes without it.

This assumes that a slip in one file cannot hide a failure in another. Slip `room-limit` makes one of today's tests
run forever. A test that is not done after 10 minutes counts as failed.

The run was not one clean pass. A first attempt was thrown away because its database ran out of disk. The second one
stopped at `room-limit` and went on with the 10 minute limit. Groups 6 to 8 ran on a copy of the same machine.

[compare.tsv](evidence/compare.tsv) has every slip and the tests that noticed it. [runs.tsv](evidence/runs.tsv) has the
group runs.

## Run it

Use a disposable Linux machine with Docker, Rust, Node 22, Python 3.12 and `psql`.

```sh
cd tests/invariants-3463
./run.sh check /tmp/check       # every rule, about 15 minutes
./run.sh suite /tmp/suite       # today's whole suite, set up like CI
./run.sh compare /tmp/compare   # one slip per rule, about 4 hours
python3 inventory.py > evidence/inventory.tsv
```

`check` exits with 1 when a verdict differs from `claims.tsv`, or when a broken rule fails with another message than
the one in `evidence/traces.txt`. A fixed bug also does that. Then move its test from `broken` to `holds`, change its
row and remove its message.

## Regression, variation and rollback

- On `8110ad0bb` the whole suite gives the same counts without this folder (2 runs) and with it (3 runs). Nothing failed.
  [suites.tsv](evidence/suites.tsv) has the counts.
- `check` ran once on `0162cca1a` in 15 minutes, with 47,358,587 cases. On `8110ad0bb` it ran 3 times, on 3 machines of
  the same size, and gave the same verdicts and cases each time.
- With the 3 fixes undone, their 3 checks fail again. The 5 slips in `queue.rs` were rewritten for the current code, and
  each is noticed by the check of its own rule.
- Deleting the folder gives back main's exact tree. `git write-tree` returns `8cc062319f` for both.

## What the proofs rest on

- `checks/` calls the bot's own functions and copies none of their logic. Database rules run against PostgreSQL 18
  with every migration applied.
- `proofs/` runs [Kani](https://model-checking.github.io/kani/) 0.69.0 on the real `lease.rs`, `occupancy.rs` and
  `timers.rs`. The proofs of the voice timers let the occupancy timer answer anything, so they do not depend on it.
- Times stay below 34 years of uptime.
- One calculation in `occupancy.rs` is too slow for the solver: the next multiple of 30 seconds. The proofs allow any
  value up to 30 seconds ahead there. That is more than the bot can do, so the proofs still count.
- The sticky trace runs through the real message handler in a copy of the bot, with a fake Discord.
- Sequences start from the state that `claims.tsv` names, or from an empty one. A longer sequence than the bound could
  still break a rule.
- The time zone checks trust tzdata 2026.6. `zones.py` wrote `evidence/zones.tsv` from it.
- One worker wakes when its timer says so, and the clock never runs backwards.

## Not covered

[inventory.tsv](evidence/inventory.tsv) lists the places that state or assume a rule. It counts lines, not rules.

It leaves out 88 files about security, access and abuse. Of the other 478 files, 35 have a claim. The 478 files state
a rule on 3,705 comment lines, and 581 of those lines are in the 35 files. That is 16% of the lines. It does not mean
that every rule in those 35 files is proved.

- Security, access and abuse rules are left out on purpose.
- The Worker, the Discord client, the SQL constraints and almost all of the bot's runtime have no claim here.
  `voice_rooms.rs` in the bot is the largest gap.
- The inventory only finds rules that someone wrote down or asserted. An unwritten rule can be missing from both lists.

## Unresolved

- **Fair order and play next.** With fair order on, a new song can go ahead of the second song somebody added with
  play next. No text says which should win.
- **Empty voice rooms.** If Discord keeps saying "empty" during every check for 120 seconds, the bot leaves even when
  people are present. That needs a wrong signal every time, so it is not counted as broken.
- **Daily message XP.** The cap of 150 can never apply, because the steps end at 100. One of the two is a leftover.
- **Weekly decay.** The function is correct, and nothing calls it.
- **Next event.** `/next-event` looks only at the first 5 events. A member who cannot open those is told there are none.
  This comes from reading the code. No test replays it.
