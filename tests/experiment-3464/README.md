# Is every Discord event safe to process twice?

Experiment for [#3464](https://github.com/TogetherWeOwn/two-bot-next/issues/3464).

**Verdict: a smaller proven gain.** Sent twice in a row, 12 of 81 cases still leave something extra, down from 68. Nobody gets a second goodbye. Welcomes and XP were already safe. No real second event was lost to the change. Ten of the 12 are extra history rows kept on purpose, and two are an extra line in the role history.

## What was measured

`replay.py` starts the real bot against a fake Discord and a throwaway Postgres, and sends 81 made-up cases that cover every event type the bot handles. An effect is one database row, or one Discord call that changes something. Each run's effects are compared with a run where every event arrived once.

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

Two rounds each. A range means the rounds differed.

| Delivery | Cases affected, before | after | Extra effects, before | after |
|---|---|---|---|---|
| once again | 0 | 0 | 0 | 0 |
| resume | 0 | 0 | 0 | 0 |
| back to back | 68 | **12** | 70 to 71 | **12** |
| later | 70 | **15** | 80 | **19** |
| restart | 71 | **20** | 83 | **27** |
| two bots | 69 | **18** | 93 to 94 | **22 to 23** |
| real repeat, back to back | 69 | **13 to 14** | 198 | **29** |
| real repeat, two bots | 71 to 72 | **21 to 23** | 201 | **49 to 50** |

With every event sent once, old and new leave the same effects. With real repeats they do too, except one reply to a second ticket press that was missing in one of two rounds. The log shows [#3497](https://github.com/TogetherWeOwn/two-bot-next/issues/3497), and the old version loses the same reply in other deliveries.

Lost effects, before and after: at most 1 in the real repeats back to back, and 1 to 3 against 2 to 4 with two bots. All are the ticket reply or the milestones in [#3507](https://github.com/TogetherWeOwn/two-bot-next/issues/3507).

An earlier run of the fixed version had one difference with every event sent once: automod left a bad message up. The old version does it as often when the same moment is forced, in 1 of 8 starts each. It is [#3512](https://github.com/TogetherWeOwn/two-bot-next/issues/3512) and has nothing to do with duplicates.

The fix looks up the last 300 seconds before each write to the event history. On a made-up table of a million rows that takes about 0.5 ms, and 3 ms when those 300 seconds hold 6,000 rows of one kind.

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
python3 replay.py --bot ../../../before/target/debug/two-bot --label before --work /tmp/x3464-before --out before.json --rounds 2 --jobs 10
python3 replay.py --bot ../../target/debug/two-bot --label after --work /tmp/x3464-after --out after.json --rounds 2 --jobs 10
python3 compare.py before.json after.json > results.md
```

One round takes about four minutes. Add `--deliveries "once;back to back"` for a short run. Use fewer `--jobs` on a small computer. The issues above depend on timing, so a count can differ by one or two between runs.

These tests cover the same rule in the test suite:

- `redelivery_under_a_new_sequence_leaves_what_one_delivery_leaves`, `real_repeats_in_one_burst_all_count` and `onboarding_queue_one_goodbye_for_each_real_leave` in `crates/bot/src/gateway_tests`
- `two_connections_store_each_event_once`, `the_same_event_long_after_counts_again` and `events_that_cannot_be_told_apart_are_all_kept` in `crates/cutover/tests/guild_dispatch_capture.rs`

## Files

- `results.md` has every table that `compare.py` prints.
- `late-sticky-copy.patch` fixes [#3506](https://github.com/TogetherWeOwn/two-bot-next/issues/3506) and has its own test. It is not applied because #3451 changes the same file.
