# How many Discord servers fit on one machine

This is the measurement for [#3457](https://github.com/TogetherWeOwn/two-bot-next/issues/3457), which asks for 100 times more servers on the same hardware.

**Verdict: the 100x target is missed, with a smaller proven gain of about 5.7 times.** In 4 CPU cores and 8 GiB, today's setup held 150 simulated servers for three hours. The changed setup held 850.

| Setup | Held for 3 hours | Failed at | Most memory used |
|---|---:|---:|---:|
| Today: each bot connects to Postgres itself | 150 servers | 160, out of memory | 8,036 MiB |
| Changed: shared connections, smaller bot settings, spaced starts | 850 servers | 1,100, out of memory | 7,719 MiB |

At 850 servers, all 926,077 messages were saved and all 153,850 measured commands were answered. No row or reply went to the wrong server. Memory had stopped growing in both setups.

The changed setup also passed three hours at 900 servers, with 105 MiB left. That was a single run, so I report 850, which passed twice. Going from 850 to 900 took 368 MiB, so 950 should not fit. I did not run it.

The gain comes from how the bots are run, not from a change to the bot. Nothing here is deployed.

## The changed setup

1. **One PgBouncer in front of Postgres.** Each bot keeps about 10 database connections open, nearly all idle, and each costs Postgres about 3 MiB. With PgBouncer, 850 bots shared 36.
2. **One memory arena and one worker thread per bot.** This takes a bot from about 12 MiB to 7.3.
3. **One bot starts every half second.** Every 15 minutes, each bot runs a cleanup that blocks saving for every server in the database. Bots that start together also clean up together.

The third step came from a failure. At 1,100 servers without it, one run passed an hour, and the repeat lost every bot after 15 minutes. The cleanups had queued for up to 9.7 seconds, and a bot stops when it can't save its place within 5.

## What limits it

Memory is the limit for both setups. TWO Bot is built for one Discord server per process ([ADR 0001](../../docs/adr/0001-discord-framework.md)), so more servers means more processes.

100 times today is 15,000 servers, or 0.55 MiB each. One bot process needs about 7.3. The changed setup also uses about 0.85 cores per 1,000 servers, so 15,000 would need about 13 cores. Getting there means one process that serves many Discord servers and does less than a third of the work for each. That is a redesign, so I stopped here.

The cleanups are probably next. In the three-hour run at 850 servers, the slowest cleanup took 3.9 seconds, and the slowest save took 2.998, just inside the 3-second limit.

## How it was measured

- One container holds the bots, Postgres and PgBouncer, limited to 4 cores and 8 GiB with no swap and no outside network. A second container plays Discord. It used under 0.05 cores, so it was not the limit.
- Every server has 107 members, 8 text channels and the same traffic each minute: 6 messages, 1 `/rank`, 1 voice join and 1 voice leave. That is 12,960 events a day. ADR 0001 expects "low thousands".
- **Bots start at full size.** A bot remembers the last 100 messages of each channel, so at this traffic it grows for about 5 hours. I found that by playing the traffic 10 times faster. Each one first gets 1,800 messages from other bots, which fill that memory and earn no XP.
- A run passes when 95% of commands get a first response within 150 ms, no command or saved event takes over 3 seconds, and there are no errors, lost messages, wrong-server rows or out-of-memory kills.
- People belong to several servers at once, and every stored message is compared with the server, member and channel it was sent to. When I moved one stored message to another server, and when I broke the `/rank` reply, the run failed as it should.

Both setups ran at the same time, so they saw the same load from the rest of the machine. 95% of commands got a first response within 6.4 ms in today's setup and 6.6 ms in the changed setup. That is no real difference, and both are far inside the limit.

## Earlier numbers that did not hold

I first reported 1,100 servers, or 7.3 times. The bots in those runs had not finished growing. A three-hour run at 1,100 ran out of memory after 91 minutes.

[`results.jsonl`](results.jsonl) has the runs behind these numbers, including the failed ones. I left out early trials, and six runs that were cut off or distorted when other work used up the shared machine's memory. The `stage` field says how each was measured:

| `stage` | Bots at full size | Checks |
|---|---|---|
| `final` | yes | all of the above |
| `growing` | no | all of the above |
| `first` | no | missed a failed `/rank` and some messages stored under the wrong server |

## Bug found on the way

An XP award and a cleanup can deadlock, which stops the bot that made the award. The failing test and the fix are already in `main` ([#3511](https://github.com/TogetherWeOwn/two-bot-next/pull/3511)). Both setups ran a bot with that fix, so the bug does not make today's number look worse. The `first` runs that name the bot `today` did not have it.

## What this does not show

- **Servers with more channels.** A bot's memory grows with the number of active channels. These servers have 8, so real ones with more would fit fewer to a machine.
- **Other features.** The traffic covers messages, `/rank` and voice. Music, feeds and Steam jobs were off.
- **A separate database machine.** The database ran inside the same limits as the bots, which is where today's limit comes from. Disk flushes were off, so disk speed is not part of the result.
- **Production's database.** PgBouncer was only tried with the Postgres in this test.
- **A restart of everything at once.** Spaced starts mean 850 bots take about 7 minutes to come up.

## Run it again

You need Docker, Python 3.10 or newer and the Rust toolchain. Start in the repository root.

```sh
git worktree add --detach /tmp/two-bot-3457 b4742b816
(cd /tmp/two-bot-3457 && cargo build --release --locked -p two-bot)

cd tests/experiment-3457
docker build -t experiment-3457-box .
cargo build --release --locked

# Before, then after. Each needs up to 8 GiB of free memory and a little over 3 hours.
export MEASURE=10860 BOT=/tmp/two-bot-3457/target/release/two-bot
python3 run.py repeat --no-lock --run direct=$BOT@150 --out /tmp/before
python3 run.py repeat --no-lock --run spaced=$BOT@850 --out /tmp/after
```

`MEASURE=3660` gives the one-hour version. `run.py search` looks for a setup's limit with short runs.
