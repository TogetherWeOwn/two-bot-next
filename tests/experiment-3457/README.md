# How many Discord servers fit on one machine

This is the measurement for [#3457](https://github.com/TogetherWeOwn/two-bot-next/issues/3457), which asks for 100 times more servers on the same hardware.

**Verdict: the 100x target is missed, with a smaller proven gain of about 7.3 times.** In 4 CPU cores and 8 GiB, today's setup held 150 simulated servers for an hour. The changed setup held 1,100.

| Setup | Held for an hour | Failed at | Most memory used |
|---|---:|---:|---:|
| Today: each bot connects to Postgres itself | 150 servers | 160, out of memory | 7,624 MiB |
| Bots share one PgBouncer, and each gets one memory arena and one worker thread | 1,100 servers | 1,300, commands went unanswered | 7,583 MiB |

The changed setup also passed an hour at 1,200 servers. It had 29 MiB left and was still growing, so I don't count that as held.

At 1,100 servers, all 406,452 messages were saved and all 67,100 measured commands were answered. No row or reply went to the wrong server. [`results.jsonl`](results.jsonl) has every run of the final test setup, including the failed ones.

The gain comes from how the bots are run, not from a change to the bot. Nothing here is deployed.

## What limits it

TWO Bot is built for one Discord server per process ([ADR 0001](../../docs/adr/0001-discord-framework.md)), so more servers means more processes.

- **Today, Postgres memory runs out first.** Each bot keeps about 10 database connections open, nearly all idle, and each costs Postgres about 3 MiB. With PgBouncer in front, 1,100 bots shared 41.
- **After that, the bots' own memory runs out.** Each one uses about 5.4 MiB after an hour. PgBouncer alone, without the smaller bot settings, passed 31 minutes at 700 servers and ran out of memory at 800.
- **Retention sweeps come next.** Every bot's sweep locks tables for the whole database, so only one can run at a time. At 1,300 servers they queued up. In the worst minute the typical sweep took 4.4 seconds, not the usual 0.03.

100 times today is 15,000 servers, or 0.55 MiB each. That is about a tenth of what one bot process needs. The changed setup also uses about 0.9 cores per 1,000 servers, so 15,000 would need about 14 cores. Getting there means one process that serves many Discord servers and does less than a third of the work for each. That is a redesign, so I stopped here.

## How it was measured

- One container holds the bots, Postgres and PgBouncer, limited to 4 cores and 8 GiB with no swap and no outside network. A second container plays Discord. It used under 0.05 cores, so it was not the limit.
- Every server has 107 members and the same traffic each minute: 6 messages, 1 `/rank`, 1 voice join and 1 voice leave. That is 12,960 events a day. ADR 0001 expects "low thousands".
- A run passes when 95% of commands get a first response within 150 ms, no command or saved event takes over 3 seconds, and there are no errors, lost messages, wrong-server rows or out-of-memory kills.
- People belong to several servers at once, and every channel ID names its server. A mixed-up server therefore shows up as a row that should not exist. To test this check, I moved one row to another server during a run, and that run failed.

For timing, both versions took turns three times while holding a lock that keeps other timed jobs off the machine. The host was still busy with other work.

| One-minute runs, taking turns | Passed | First response, 95% of commands |
|---|---:|---:|
| Today's setup, bot without the deadlock fix, 150 servers | 2 of 3 | 3.7, 6.6 and 7.3 ms |
| Changed setup, bot with the fix, 1,200 servers | 3 of 3 | 4.5, 8.1 and 9.8 ms |

The ranges overlap, so this shows no speed difference. Both are far inside the limit.

## Bug found on the way

An XP award and a retention sweep can deadlock, which stops the bot that made the award. That caused the failed run in the table above. The failing test and the fix are already in `main` ([#3511](https://github.com/TogetherWeOwn/two-bot-next/pull/3511)).

The hour-long runs use a bot with that fix for both setups, so the bug does not make today's number look worse.

## What this does not show

- **Longer than an hour.** At 1,100 servers, memory was still rising by about 14 MiB a minute at the end, though more slowly than before. Today's setup had levelled off.
- **Other features.** The traffic covers messages, `/rank` and voice. Music, feeds and Steam jobs were off.
- **A separate database machine.** The database ran inside the same limits as the bots, which is where today's limit comes from. Disk flushes were off, so disk speed is not part of the result.
- **Production's database.** PgBouncer was only tried with the Postgres in this test.

## Run it again

You need Docker, Python 3.10 or newer and the Rust toolchain. Start in the repository root. `results.jsonl` calls the first bot `today` and the second `fixed`.

```sh
git worktree add --detach /tmp/two-bot-3457 8110ad0bb   # before the deadlock fix
(cd /tmp/two-bot-3457 && cargo build --release --locked -p two-bot && cp target/release/two-bot /tmp/two-bot-today)
git -C /tmp/two-bot-3457 switch --detach b4742b816      # with it
(cd /tmp/two-bot-3457 && cargo build --release --locked -p two-bot && cp target/release/two-bot /tmp/two-bot-fixed)

cd tests/experiment-3457
docker build -t experiment-3457-box .
cargo build --release --locked

# Before, then after: an hour each
export SETTLE=60 MEASURE=3660
python3 run.py repeat --no-lock --run direct=/tmp/two-bot-fixed@150 --out /tmp/before
python3 run.py repeat --no-lock --run lean=/tmp/two-bot-fixed@1100 --out /tmp/after

# Timing, taking turns
SETTLE=30 MEASURE=60 python3 run.py repeat --repeat 3 --out /tmp/timed \
  --run direct=/tmp/two-bot-today@150 --run lean=/tmp/two-bot-fixed@1200
```

`run.py search` finds a setup's rough limit with short runs. Those read high, because memory keeps growing long after boot.
