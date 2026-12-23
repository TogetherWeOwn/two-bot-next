# Is every Discord event safe to process twice?

Experiment for [#3464](https://github.com/TogetherWeOwn/two-bot-next/issues/3464).

**Verdict: a smaller proven gain.** Sent twice in a row, 13 of 82 cases still leave something extra, down from 69 to 71. Nobody gets a second goodbye. Welcomes and XP were already safe. Every real repeat in the replay still counts. Eleven of the 13 are extra history rows kept on purpose, and two are an extra line in the role history.

Earlier versions of this page missed six mistakes. All are fixed:

- The first version of the change [lost real typing](#correction-typing-that-arrives-out-of-order).
- A typing repeat after five quiet minutes [could count twice](#correction-a-repeat-after-five-quiet-minutes).
- Text from [AutoMod actions](#correction-automod-text-in-the-stored-hash) was in a stored hash.
- So was text from [message edits and polls](#correction-message-text-in-the-hash-of-edits-and-polls).
- The same event with its JSON fields [in another order](#correction-the-order-of-json-fields) was stored again.
- When the bot was removed from a server twice within five minutes, [the second removal was lost](#correction-two-removals-of-the-bot).

The last four fixes are newer than the two full replays below. A [short replay](#short-replay-of-the-hash-fixes) covers the first three of them. No replay case removes the bot from a server.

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

There were two runs on two computers, with two rounds each. A range means the rounds differed. In each run the versions ran side by side, so they had the same load. Before is the version before #3500, and Now is `755dc019`, the code before the AutoMod fix.

Cases that left something extra, of 82:

| Delivery | Run 1, before | `d5c06d0b` | Run 2, before | `d5c06d0b` | Now |
|---|---|---|---|---|---|
| once again | 0 | 0 | 0 | 0 | 0 |
| resume | 0 | 0 | 0 | 0 | 0 |
| back to back | 71 | **12 to 13** | 69 | 12 | **12** |
| later | 71 | **15** | 71 | 15 | **15** |
| restart | 72 | **22** | 72 | 22 | **22** |
| two bots | 70 | **20** | 70 | 20 to 21 | **20** |
| real repeat, back to back | 70 | **14** | 70 | 14 | **13 to 14** |
| real repeat, two bots | 70 | **22 to 23** | 71 | 23 to 24 | **23 to 24** |

Extra effects:

| Delivery | Run 1, before | `d5c06d0b` | Run 2, before | `d5c06d0b` | Now |
|---|---|---|---|---|---|
| back to back | 74 | **12 to 13** | 71 to 72 | 12 | **12** |
| later | 81 | **19** | 81 | 19 | **19** |
| restart | 84 | **29** | 84 | 29 | **29** |
| two bots | 106 to 112 | **42 to 44** | 94 to 97 | 25 to 26 | **24** |
| real repeat, back to back | 202 to 203 | **30 to 31** | 199 to 200 | 29 | **29** |
| real repeat, two bots | 230 to 237 | **83 to 84** | 202 to 204 | 48 to 51 | **52 to 55** |

In run 2, `d5c06d0b` and Now have the same typing, goodbyes and welcomes in every delivery and round. This replay sends each repeat too soon to reach the five-minute limit, so [`quiet.py`](#correction-a-repeat-after-five-quiet-minutes) checks that. The cases that differ between the two are a ticket reply ([#3497](https://github.com/TogetherWeOwn/two-bot-next/issues/3497)), a custom command and message milestones ([#3507](https://github.com/TogetherWeOwn/two-bot-next/issues/3507)). They also differ between two rounds of one version.

`755dc019` still counted a repeated update without an edit time once, so it has 12 cases back to back and not 13. In one round of run 1 a ticket opening failed, which made 13. It fails without this change too.

With every event sent once, old and new leave the same effects in both runs. With real repeats they do too, except one reply to a second ticket press. The old version lost it in one round of run 1, and `755dc019` in one round of run 2. That is [#3497](https://github.com/TogetherWeOwn/two-bot-next/issues/3497). Goodbyes, welcomes and typing after real repeats, the same in both runs:

| Real repeats, each round | Real events | Before | `85b6ddeb` | Now |
|---|---|---|---|---|
| Goodbyes | 3 | 3 | 3 | 3 |
| Goodbyes, every event sent twice | 3 | **5** | not run | 3 |
| Goodbyes, two bots | 3 | **6** | not run | 3 |
| Welcomes | 3 | 3 | 3 | 3 |
| Typing, older second last | 2 | 2 | **1** | 2 |

What duplicates still cost: when real repeats reach two bots, the new version loses a second-message or third-message milestone in most rounds ([#3507](https://github.com/TogetherWeOwn/two-bot-next/issues/3507)), or a ticket reply. The old version loses them too in some rounds, so these counts change from run to run.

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

Now the running bot remembers in memory which seconds it counted, and adds a second only after its commit succeeds. The row is written as it was before this change, with nothing new stored. `typing, older second last` is the replay case that was missing.

The same typing tests on three builds. The numbers are what the test read, and bold means wrong. Now is `54db4997` here. The current code passes the same tests:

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

## Correction: a repeat after five quiet minutes

Until `d5c06d0b` this page said that the bot remembers a second for five minutes. That was wrong in two ways. The only test for it cleared the memory by hand, so it could not show either.

- **The memory lasts longer when it is quiet.** The bot forgets old seconds only right after it stores activity. With nothing to store, a second stays until the next activity or a restart.
- **A retry could count twice.** The first copy after five quiet minutes added nothing. But storing that copy made the bot forget the second, so the next copy counted. Erased typing could come back the same way.

Now each copy renews the memory, so the five minutes run from the last time the bot saw the second. The first copy after a quiet time is still ignored, as before. Forgetting on a timer, or checking the age before the lookup, would make that copy count twice.

The tests use a simulated clock and the bot's real write to Postgres, with a new bot for each case and nothing stored in between unless the case says so. Every copy has a new sequence. The numbers are the stored total after the first copy and after its retry. One is right, and bold means wrong.

| The copy arrives | Before #3500 | `d5c06d0b` | Now |
|---|---|---|---|
| 300000 ms later, quiet | **2, 3** | 1, 1 | 1, 1 |
| 300001 ms later, quiet | **2, 3** | 1, **2** | 1, 1 |
| a day later, quiet | **2, 3** | 1, **2** | 1, 1 |
| 300001 ms later, after a plain message | **2, 3** | 1, **2** | 1, 1 |
| 300001 ms later, after a commit of the copy that failed | **2, 3** | 1, **2** | 1, 1 |
| 300000 ms later, after someone else typed | **2, 3** | 1, 1 | 1, 1 |
| 200000 ms later, and again at 300001 ms after someone else typed | **2, 3** | 1, **2** | 1, 1 |
| 300001 ms later, after someone else typed | **2, 3** | **2**, 2 | **2**, 2 |
| 300001 ms after the member was erased, both seconds twice | **comes back** | **comes back** | stays erased |

The second to last row is the limit that is left. The other member's typing made the bot forget, so the copy counts once more. Erased typing has the same limit. In a separate check on `755dc019`, both erased seconds came back when they were sent again after someone else's typing. Before #3500, any repeat did both. To stop it, the seconds would have to be kept longer or stored ([#3519](https://github.com/TogetherWeOwn/two-bot-next/issues/3519)).

`quiet.py` does the same with the real bot, a fake Discord and real waiting:

| The copy arrives | `d5c06d0b` | Now |
|---|---|---|
| after 285 s of quiet | 1, 1 | 1, 1 |
| after 310 s of quiet | 1, **2** | 1, 1 |
| after 900 s of quiet | 1, **2** | 1, 1 |
| after 310 s of quiet and a plain message | 1, **2** | 1, 1 |
| after 310 s of quiet and someone else's typing | **2**, 2 | **2**, 2 |

The first copy adds nothing even after 900 s, so the running bot does keep a second longer than five minutes when nothing else is stored.

## Correction: AutoMod text in the stored hash

The key of a stored row ends in a hash of what the event says. Up to `ac3083439` that hash left out an AutoMod action's `content`, but covered three other text fields. So text from a member's message was part of a stored hash, and the same action with other text was stored again.

Now the hash covers only the IDs of the message, rule, member, channel and alert, and the action type. The same message, rule and action, sent under successive sequences:

| Sent, in this order | Rows, `ac3083439` | Now |
|---|---|---|
| the action | 1 | 1 |
| with another `content` | 1 | 1 |
| with another `content` and `matched_content` | **2** | 1 |
| with another `matched_keyword` | **3** | 1 |
| with another `custom_message` | **4** | 1 |

An action on another message, by another rule, of another type or with another alert still gets its own row, and a repeat of each adds nothing. Actions without a message ID still keep one row for each delivery.

## Correction: message text in the hash of edits and polls

Up to `3c791a6ce` the hash of a message edit left out the message's own text, but covered everything else that Discord sent. That includes quoted and forwarded messages, link previews, file names and descriptions, polls and buttons. The hash of a new poll covered its question and answers.

Now the hash of an edit covers four things: the edit time in microseconds, whether the message is pinned, its flags, and how many embeds it has. The hash of a new poll covers the IDs of the message and its author.

Two parts of the bot store edits, and the settings decide which one runs. Both gave the same numbers. Every update has a new sequence, unless the row says otherwise. Bold means wrong.

| Sent | Right | `3c791a6ce` | Now |
|---|---|---|---|
| One edit, then the same edit with other text in one of nine places, such as the quoted message | 1 | **2** | 1 |
| The same delivery with other text in one of those nine places: different stored keys | 1 | **10** | 1 |
| An edit twice, then another edit one microsecond later twice | 2 | 2 | 2 |
| An edit twice, then the message pinned, with other flags or without its embeds, twice | 2 | 2 | 2 |
| Ten edits to two connections at once, with other quoted text in the second copy | 10 | **20** | 10 |
| Ten updates without an edit time to two connections at once | 10 | **1** | **20** |
| An update without an edit time, the same delivery twice | 1 | 1 | 1 |
| A new poll and the same poll with other text, in turn, two of each | 1 | **4** | 1 |

Two limits are left:

- **No edit time.** Discord sends no edit time when a message that was never edited is pinned or gets a link preview. A second pin can then look exactly like a repeat, and `3c791a6ce` dropped it. Now every delivery keeps its row, so a repeat adds one.
- **The same edit time.** Discord sends the old edit time again when something else about the message changes. A new pin state, new flags or another number of embeds still count. If only the text of a link preview changed within 300 seconds, the update counts as a repeat.

An edit time that isn't a date never gets as far as the hash in one of the two parts. It drops the whole update, as it did before #3500.

## Correction: the order of JSON fields

The hash was made from the JSON as it arrived, in the order of its fields. That order has no meaning, but another order gave another hash. The [review of `3c791a6ce`](https://github.com/TogetherWeOwn/two-bot-next/pull/3500#pullrequestreview-6473342024) found it with an AutoMod action.

Now an AutoMod action and an edit put their few values in a fixed order. All other events have their fields sorted first. Rows after each of four copies, where every second copy has its fields reversed:

| Sent | `3c791a6ce` | Now |
|---|---|---|
| an AutoMod action | 1, **2, 3, 4** | 1, 1, 1, 1 |
| a message edit, in both parts of the bot | 1, **2, 3, 4** | 1, 1, 1, 1 |
| an AutoMod rule change | 1, **2, 3, 4** | 1, 1, 1, 1 |
| a new poll | 1, **2, 3, 4** | 1, 1, 1, 1 |

## Correction: two removals of the bot

Up to `15daea8b0` a removal of the bot from a server counted as a repeat when the last removal was less than 300 seconds old. The [review of `15daea8b0`](https://github.com/TogetherWeOwn/two-bot-next/pull/3500#pullrequestreview-6474890868) found it. The bot is removed, added back 30 seconds later, and removed again 30 seconds after that:

| Version | Stored |
|---|---|
| `15daea8b0` | removed, added |
| Now | removed, added, removed |

A server snapshot lies between the two removals, but a restart records one too, so it can't tell a real removal from a copy. Now every removal keeps its row, as before #3500, and a repeat adds one.

## Short replay of the hash fixes

The real bot at `3c791a6ce` and at `3d8f03390`, side by side, with the same 82 cases and two rounds. Cases that left something extra:

| Delivery | `3c791a6ce` | Now |
|---|---|---|
| back to back | 12 | **13** |
| two bots | 20 | **21** |

The one more is `message edited without a time`, in every round. Its repeat now leaves a second row in the event history, as described above. Sent once, both versions leave the same effects. With real repeats both keep every edit: two with an edit time and three without, in both rounds.

Two things differed in one round only. `3d8f03390` lost the reply to a second ticket press ([#3497](https://github.com/TogetherWeOwn/two-bot-next/issues/3497)), as other versions did above. Voice visits differed with two bots ([#3504](https://github.com/TogetherWeOwn/two-bot-next/issues/3504)).

The deliveries `later` and `restart`, and real repeats sent twice, were not run again. They should gain the same row.

## Where the database tests ran

Every database was a throwaway PostgreSQL 18 with made-up data.

| What | Where |
|---|---|
| Run 1 and the typing tests of the first correction | a development server, in a network with no way out, with programs that GitHub Actions built |
| Run 2, `quiet.py`, and the tests of the later corrections | Boat cloud machines, each in a network with no way out, with programs built there |
| Capture tests, with all the typing tests | also in the `Test` job of the pull request |
| Gateway tests marked `#[ignore]` | only on the two computers above, because pull request CI skips them |

## The rule

Discord sends no event ID, and a copy can have a new sequence. So a copy is known by its place. Everything that happens to one member, role or reaction is a history. The same event twice in a row, within 300 seconds, happened once. A real second time has something different in between.

[`docs/event-store.md`](../../docs/event-store.md) describes it. The code is in `crates/cutover/src/guild_dispatch_capture/event_identity.rs`.

## What still doubles

Kept on purpose, because a copy and a real second event look exactly the same and dropping one could lose a real one. These add an extra row to the event history and nothing a member sees:

- webhook and integration list changes, pin changes, voice effects and thread list syncs
- automod actions without a message ID
- message updates without an edit time, as when someone pins a message that was never edited
- server snapshots, and removals of the bot from the server
- cleared reactions, and a reaction on a message that was cleared within the 300 seconds

Not fixed here:

| What | Seen when | Issue |
|---|---|---|
| A voice visit is recorded twice | two bots overlap, or after a restart | [#3504](https://github.com/TogetherWeOwn/two-bot-next/issues/3504) |
| The role history gets a second line. The role itself is right. | any repeat of a role-menu reaction | [#3505](https://github.com/TogetherWeOwn/two-bot-next/issues/3505) |
| A sticky message is posted again | a late copy of an old message | [#3506](https://github.com/TogetherWeOwn/two-bot-next/issues/3506), fixed by the patch in this folder |
| A typing second counts twice | two bots overlap, after a restart under a new session, or once the bot forgot the second. It forgets when it stores activity more than five minutes after it last saw the second | [#3519](https://github.com/TogetherWeOwn/two-bot-next/issues/3519). To stop it, the times a member typed would have to be stored, and [`docs/privacy.md`](../../docs/privacy.md) allows only daily counts. |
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

To repeat the check after five quiet minutes, which takes 16 minutes:

```bash
python3 quiet.py --bot ../../target/debug/two-bot --label after --work /tmp/x3464-quiet --out quiet.json
```

To make the tables again from the results kept here:

```bash
python3 compare.py raw/second-run/before.json.xz raw/second-run/after.json.xz > results.md
python3 compare.py raw/second-run/before.json.xz raw/second-run/d5c06d0b.json.xz
python3 compare.py raw/before.json.xz raw/after.json.xz      # run 1, where after is d5c06d0b
python3 compare.py raw/before.json.xz raw/85b6ddeb.json.xz   # the typing that the first version lost
python3 compare.py raw/edit-fix-run/3c791a6ce.json.xz raw/edit-fix-run/3d8f03390.json.xz   # the short replay
```

These tests cover the same rule in the test suite:

- `redelivery_under_a_new_sequence_leaves_what_one_delivery_leaves`, `real_repeats_in_one_burst_all_count` and `onboarding_queue_one_goodbye_for_each_real_leave` in `crates/bot/src/gateway_tests`
- `each_removal_of_the_bot_is_stored` in `crates/bot/src/gateway_lifecycle_capture.rs`
- the five tests in `crates/bot/src/gateway_edit_capture_tests.rs`, each for both parts of the bot that store edits
- `field_order_is_not_part_of_the_stored_identity`, `poll_text_is_not_part_of_the_stored_identity`, `automod_text_is_not_part_of_the_stored_identity`, `different_automod_actions_are_all_kept`, `automod_actions_without_a_message_id_are_all_kept`, the 11 tests from `every_typing_second_counts_in_any_order` to `a_repeat_does_not_bring_erased_typing_back`, `two_connections_store_each_event_once`, `the_same_event_long_after_counts_again` and `events_that_cannot_be_told_apart_are_all_kept` in `crates/cutover/tests/guild_dispatch_capture.rs`

## Files

- `results.md` has every table that `compare.py` prints for run 2, before and now.
- `raw/` has run 1, where `after` is `d5c06d0b`, the run of `85b6ddeb`, and the output of the typing tests on those versions.
- `raw/second-run/` has run 2. `raw/quiet-*.json` has the results of `quiet.py`, and `raw/quiet-tests.txt` the output of the tests with the simulated clock.
- `raw/automod-tests.txt` has the output of the capture tests before and after the AutoMod fix. All IDs are made up.
- `raw/edit-tests.txt` has the output of the tests of edits, polls and field order before and after those fixes, with the stored keys and rows. `raw/edit-fix-run/` has the short replay.
- `raw/removal-tests.txt` has the output of the tests before and after the fix for two removals.
- `late-sticky-copy.patch` fixes [#3506](https://github.com/TogetherWeOwn/two-bot-next/issues/3506) and has its own test. It is not applied because #3451 changes the same file.
