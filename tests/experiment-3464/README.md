# Is every Discord event safe to process twice?

Experiment for [#3464](https://github.com/TogetherWeOwn/two-bot-next/issues/3464).

**Verdict: a smaller proven gain.** Sent twice in a row, 12 of 82 cases still leave something extra, down from 71. Nobody gets a second goodbye. Welcomes and XP were already safe. Every real repeat in the replay still counts. Ten of the 12 are extra history rows kept on purpose, and two are an extra line in the role history. The first version of this change did lose real typing. [That is corrected below](#correction-typing-that-arrives-out-of-order).

## What was measured

`replay.py` starts the real bot against a fake Discord and a throwaway Postgres, and sends 82 made-up cases that cover every event type the bot handles. An effect is one database row, or one Discord call that changes something. Each run's effects are compared with a run where every event arrived once.

| Delivery | How the event arrives again |
|---|---|
| once again | It doesn't. The same run a second time shows the noise. |
| resume | Same session, same sequence. |
| back to back | Same session, next sequence, with no gap. |
| later | Same session, new sequence, after every other event. |
| restart | To a new process with a new session. |
| two bots | To two running processes that share one database, at the same moment. |
| real repeat | The same thing really happens again, as when a member leaves, joins and leaves. Every effect must stay. |

The last two rows of the results repeat the real repeats as well. They show that a duplicate is dropped while a real second event still counts.

## Results

Two rounds each. A range means the rounds differed. Old and new ran side by side, so both had the same load on the computer.

| Delivery | Cases affected, before | after | Extra effects, before | after |
|---|---|---|---|---|
| once again | 0 | 0 | 0 | 0 |
| resume | 0 | 0 | 0 | 0 |
| back to back | 71 | **12 to 13** | 74 | **12 to 13** |
| later | 71 | **15** | 81 | **19** |
| restart | 72 | **22** | 84 | **29** |
| two bots | 70 | **20** | 106 to 112 | **42 to 44** |
| real repeat, back to back | 70 | **14** | 202 to 203 | **30 to 31** |
| real repeat, two bots | 70 | **22 to 23** | 230 to 237 | **83 to 84** |

With every event sent once, old and new leave the same effects. With real repeats they do too, except one reply to a second ticket press that the old version lost in one of two rounds. That is [#3497](https://github.com/TogetherWeOwn/two-bot-next/issues/3497). Goodbyes, welcomes and typing after real repeats:

| Real repeats, each round | Real events | Before | `85b6ddeb` | Now |
|---|---|---|---|---|
| Goodbyes | 3 | 3 | 3 | 3 |
| Goodbyes, every event sent twice | 3 | **5** | not run | 3 |
| Goodbyes, two bots | 3 | **6** | not run | 3 |
| Welcomes | 3 | 3 | 3 | 3 |
| Typing, older second last | 2 | 2 | **1** | 2 |

What duplicates still cost: with two bots the new version lost a second-message milestone in both rounds ([#3507](https://github.com/TogetherWeOwn/two-bot-next/issues/3507)) and one ticket reply. Opening a ticket failed in 1 of 2 rounds back to back, against 2 of 2 before. In other runs the old version lost milestones and the ticket reply too, so these counts change from run to run.

Most of the extra effects with two bots are voice visits ([#3504](https://github.com/TogetherWeOwn/two-bot-next/issues/3504)). They double only when the two bots handle one event in different milliseconds, so a busy computer shows more of them in both versions.

An earlier run of the fixed version had one difference with every event sent once: automod left a bad message up. The old version does it as often when the same moment is forced, in 1 of 8 starts each. It is [#3512](https://github.com/TogetherWeOwn/two-bot-next/issues/3512) and has nothing to do with duplicates.

The fix looks up the last 300 seconds before each write to the event history. On a made-up table of a million rows that takes about 0.5 ms, and 3 ms when those 300 seconds hold 6,000 rows of one kind.

### Changes to the replay since the first version

- It has the case `typing, older second last`.
- It waits until a join or leave is saved before it sends the next event. Without that, a busy computer could send the leave first, and then both versions rightly skip the welcome. Forced on purpose, that happened in 8 of 8 starts of each.
- A hash with a long run of digits is no longer taken for an ID, and a typing row is no longer compared with a reaction row.

## Correction: typing that arrives out of order

The first version of this change (`85b6ddeb`) lost real typing, and this page said that no real event was lost. That was wrong. The replay had no case for it.

The bot keeps one row for each member, channel and day, with a total. The first version took the newest second in that row as proof that every older second was counted. So when two real seconds arrived newest first, in separate flushes, the second one was dropped. It also dropped an older second after a restart, on a row from an earlier version, and between two connections. It put that newest second in `received_at`, so the rollback report could miss a new row.

Now the running bot remembers the seconds it counted in the last five minutes, in memory, and adds a second only after its commit succeeds. The row is written as it was before this change, with nothing new stored. `typing, older second last` is the replay case that was missing.

The same typing tests on three builds. The numbers are what the test read, and bold means wrong:

| Check | Right | Before #3500 | `85b6ddeb` | Now |
|---|---|---|---|---|
| Two seconds, older first, two flushes | 2 | 2 | 2 | 2 |
| Two seconds, newer first, two flushes | 2 | 2 | **1** | 2 |
| Two seconds in one flush, either order | 2 | 2 | 2 | 2 |
| Three seconds, each repeated, the last repeats almost five minutes later | 3 | **13** | **1 or 2** | 3 |
| Restart, one saved second sent again, then an older one twice | 2 | **3** | **1** | 2 |
| A row from an earlier version holding 3, then two seconds sent twice | 5 | **7** | **3** | 5 |
| Two connections of one bot, the same 20 seconds in opposite orders | 20 | **40** | **2** | 20 |
| A commit that fails, then the retry | 1 | 1 | 1 | 1 |
| One second on each side of midnight, both sent twice | 1 and 1 | **2 and 2** | 1 and 1 | 1 and 1 |
| New rows in the rollback report | 1 | 1 | **0** | 1 |
| Erased typing that is sent again | stays erased | **comes back** | **comes back** | stays erased |

The same second from another member or in another channel counts on its own. Two separate bots that each hear half of 20 seconds count 20. When both hear all 20, no second is lost, but one can count twice ([#3519](https://github.com/TogetherWeOwn/two-bot-next/issues/3519)).

## The rule

Discord sends no event ID, and a copy can have a new sequence. So a copy is known by its place. Everything that happens to one member, role or reaction is a history. The same event twice in a row, within 300 seconds, happened once. A real second time has something different in between.

[`docs/event-store.md`](../../docs/event-store.md) describes it. The code is in `crates/cutover/src/guild_dispatch_capture/event_identity.rs`.

## What still doubles

Kept on purpose, because a copy and a real second event look exactly the same and dropping one could lose a real one. These add an extra row to the event history and nothing a member sees:

- webhook and integration list changes, pin changes, voice effects and thread list syncs
- automod actions without a message ID
- server snapshots
- cleared reactions, and a reaction on a message that was cleared within the 300 seconds

Not fixed here:

| What | Seen when | Issue |
|---|---|---|
| A voice visit is recorded twice | two bots overlap, or after a restart | [#3504](https://github.com/TogetherWeOwn/two-bot-next/issues/3504) |
| The role history gets a second line. The role itself is right. | any repeat of a role-menu reaction | [#3505](https://github.com/TogetherWeOwn/two-bot-next/issues/3505) |
| A sticky message is posted again | a late copy of an old message | [#3506](https://github.com/TogetherWeOwn/two-bot-next/issues/3506), fixed by the patch in this folder |
| A typing second counts twice | two bots overlap, after a restart under a new session, or more than five minutes later | [#3519](https://github.com/TogetherWeOwn/two-bot-next/issues/3519). To stop it, the times a member typed would have to be stored, and [`docs/privacy.md`](../../docs/privacy.md) allows only daily counts. |
| A second-message milestone is lost, or a command answers twice | two bots overlap | [#3507](https://github.com/TogetherWeOwn/two-bot-next/issues/3507) |
| The reply to a second press of the ticket button is lost | within a minute of opening a ticket | [#3497](https://github.com/TogetherWeOwn/two-bot-next/issues/3497) |

After a restart the bot also deletes an own room that nobody is in. That is its normal cleanup, but a single delivery never gets that far, so the table counts it.

The work here also turned up [#3510](https://github.com/TogetherWeOwn/two-bot-next/issues/3510), a voice test that fails with and without this change.

## Repeat it

You need Linux with `unshare`, Python 3 and PostgreSQL 18. Set `PG_BIN` if its programs are not in `/usr/lib/postgresql/18/bin`. Each run has its own network with no way out.

```bash
git worktree add ../before 51d680972
(cd ../before && cargo build -p two-bot --bin two-bot --locked)
cargo build -p two-bot --bin two-bot --locked
cd tests/experiment-3464
python3 replay.py --bot ../../../before/target/debug/two-bot --label before --work /tmp/x3464-before --out before.json --rounds 2 --jobs 5 &
python3 replay.py --bot ../../target/debug/two-bot --label after --work /tmp/x3464-after --out after.json --rounds 2 --jobs 5 &
wait
python3 compare.py before.json after.json > results.md
```

This takes about nine minutes. Add `--deliveries "once;back to back"` for a short run. Use fewer `--jobs` on a small computer. The issues above depend on timing, so a count can differ by one or two between runs, and by more for voice with two bots.

To make the tables again from the results kept here:

```bash
python3 compare.py raw/before.json.xz raw/after.json.xz > results.md
python3 compare.py raw/before.json.xz raw/85b6ddeb.json.xz   # the typing that the first version lost
```

These tests cover the same rule in the test suite:

- `redelivery_under_a_new_sequence_leaves_what_one_delivery_leaves`, `real_repeats_in_one_burst_all_count` and `onboarding_queue_one_goodbye_for_each_real_leave` in `crates/bot/src/gateway_tests`
- the nine tests from `every_typing_second_counts_in_any_order` to `a_repeat_does_not_bring_erased_typing_back`, `two_connections_store_each_event_once`, `the_same_event_long_after_counts_again` and `events_that_cannot_be_told_apart_are_all_kept` in `crates/cutover/tests/guild_dispatch_capture.rs`

## Files

- `results.md` has every table that `compare.py` prints.
- `raw/` has the results the tables come from, for the old version, `85b6ddeb` and this one, and the output of the typing tests on all three. All IDs in them are made up.
- `late-sticky-copy.patch` fixes [#3506](https://github.com/TogetherWeOwn/two-bot-next/issues/3506) and has its own test. It is not applied because #3451 changes the same file.
