# How many Discord servers fit on one machine

This is the measurement for [#3457](https://github.com/TogetherWeOwn/two-bot-next/issues/3457), which asks for 100 times more servers on the same hardware.

**Verdict: the 100x target is missed, with a smaller proven gain of about 5.3 times.** In 4 CPU cores and 8 GiB, today's setup held 150 simulated servers for three hours. The changed setup held 800.

| Setup | Held for 3 hours | Failed at | Most memory used |
|---|---:|---:|---:|
| Today: each bot connects to Postgres itself | 150 servers | 160, out of memory | 8,036 MiB |
| Changed: shared connections, smaller bot settings, spaced starts | 800 servers | 850, some commands too slow | 7,327 MiB |

Two runs at 800 servers each saved all 871,602 messages and answered all 144,800 measured commands. No row or reply went to the wrong server. Memory had stopped growing in both setups.

850 servers passed one hour but not three. In the longer run, 25 of 153,850 commands took over 3 seconds to finish, and the slowest took 4.3. 900 servers passed three hours at the same time, so a run near the limit can go either way. The shared machine was quieter during the runs at 800, which helps them.

The gain comes from how the bots are run, not from a change to the bot. Nothing here is deployed.

## The changed setup

1. **One PgBouncer in front of Postgres.** Each bot keeps about 10 database connections open, nearly all idle, and each costs Postgres about 3 MiB. With PgBouncer, 800 bots shared about 40.
2. **One memory arena and one worker thread per bot.** This takes a bot from about 12 MiB to 7.3.
3. **One bot starts every half second.** Every 15 minutes, each bot runs a cleanup that blocks saving for every server in the database. Bots that start together also clean up together.

The third step came from a failure. At 1,100 servers without it, one run passed an hour, and the repeat lost every bot after 15 minutes. The cleanups had queued for up to 9.7 seconds, and a bot stops when it can't save its place within 5.

## What limits it

Memory is the limit for today's setup. The changed setup runs into slow commands first, and then memory. TWO Bot is built for one Discord server per process ([ADR 0001](../../docs/adr/0001-discord-framework.md)), so more servers means more processes.

100 times today is 15,000 servers, or 0.55 MiB each. One bot process needs about 7.3. The changed setup also uses 0.65 to 0.85 cores per 1,000 servers, so 15,000 would need 10 to 13 cores. Getting there means one process that serves many Discord servers and does less than half of the work for each. That is a redesign, so I stopped here.

The slow commands probably come from the 15-minute cleanups. By the bots' own logs, the slowest cleanup took 3.9 seconds in the failed run at 850 servers, and 1.1 in the runs at 800.

## How it was measured

- One container holds the bots, Postgres and PgBouncer, limited to 4 cores and 8 GiB with no swap and no outside network. A second container plays Discord. It used under 0.05 cores, so it was not the limit.
- Every server has 107 members, 8 text channels and the same traffic each minute: 6 messages, 1 `/rank`, 1 voice join and 1 voice leave. That is 12,960 events a day. ADR 0001 expects "low thousands".
- **Bots start at full size.** A bot remembers the last 100 messages of each channel, so at this traffic it grows for about 5 hours. I found that by playing the traffic 10 times faster. Each one first gets 1,800 messages from other bots, which fill that memory and earn no XP.
- A run passes when 95% of commands get a first response within 150 ms, no command takes over 3 seconds to answer or finish, no event takes over 3 seconds to save, and there are no errors, lost messages, wrong-server rows or out-of-memory kills.
- People belong to several servers at once, and every stored message is compared with the server, member and channel it was sent to. When I moved one stored message to another server, and when I broke the `/rank` reply, the run failed as it should.

Replies are no faster. The two setups ran side by side twice, at 150 and 850 servers, so both saw the same load from the rest of the machine. 95% of commands got a first response within 5.5 and 6.4 ms today, and 6.0 and 6.6 ms in the changed setup.

## Earlier numbers that did not hold

I first reported 1,100 servers, or 7.3 times. The bots in those runs had not finished growing. A three-hour run at 1,100 ran out of memory after 91 minutes.

I then reported 850, or 5.7 times. My check covered the first response but not when a command finished, so it missed the 25 slow ones. Every stored run has been judged again with the full rule.

[`results.jsonl`](results.jsonl) has the runs behind these numbers, including the failed ones. It leaves out early trials of the test itself. The `stage` field says how each run was measured:

| `stage` | Bots at full size | Checks |
|---|---|---|
| `final` | yes | all of the above |
| `growing` | no | all of the above |
| `first` | no | missed a failed `/rank` and some messages stored under the wrong server |
| `disturbed` | no | all of the above, but not counted: other work had used up the shared machine's memory |

## Bug found on the way

An XP award and a cleanup can deadlock, which stops the bot that made the award. The failing test and the fix are already in `main` ([#3511](https://github.com/TogetherWeOwn/two-bot-next/pull/3511)). Both setups ran a bot with that fix, so the bug does not make today's number look worse. The `first` runs that name the bot `today` did not have it.

## What this does not show

- **Servers with more channels.** A bot's memory grows with the number of active channels. These servers have 8, so real ones with more would fit fewer to a machine.
- **Other features.** The traffic covers messages, `/rank` and voice. Music, feeds and Steam jobs were off.
- **A separate database machine.** The database ran inside the same limits as the bots, which is where today's limit comes from. Disk flushes were off, so disk speed is not part of the result.
- **Production's database.** PgBouncer was only tried with the Postgres in this test.
- **A restart of everything at once.** Spaced starts mean 800 bots take about 7 minutes to come up.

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
python3 run.py repeat --no-lock --run spaced=$BOT@800 --out /tmp/after
```

`MEASURE=3660` gives the one-hour version. If you stop a run by force, remove its two containers yourself. `docker ps --filter name=experiment-3457` lists them. `run.py search` looks for a setup's limit with short runs.
