# How many Discord servers fit on one machine

This is the measurement for [#3457](https://github.com/TogetherWeOwn/two-bot-next/issues/3457), which asks for 100 times more servers on the same hardware.

**Status: not independently verified.** This page covers only the runs stored in this folder. They are my own, with simulated servers on one shared machine. The pull request is a draft for review only, and verifying the runs would not change that.

**In these runs, the 100x target was not reached.** In 4 CPU cores and 8 GiB, today's setup passed three hours with 150 simulated servers. The changed setup passed three hours with 800. Neither number is a proven maximum, so the 5.3 times between them compares two passing runs, not two limits.

## The full-size runs

All eight runs of the final test are here, including the failure. Runs in one group started in the same second on the same machine. Memory was sampled once a minute.

| Group | Setup | Servers | Measured for | Result | Slowest command to finish | Highest memory sampled, of 8,192 MiB |
|---|---|---:|---|---|---:|---:|
| A | Today | 150 | 1 hour | pass | 0.6 s | 8,036 MiB |
| A | Changed | 850 | 1 hour | pass | 1.3 s | 7,594 MiB |
| B | Today | 150 | 3 hours | pass | 0.5 s | 7,805 MiB |
| B | Changed | 850 | 3 hours | **fail** | 4.3 s | 7,719 MiB |
| B | Changed | 900 | 3 hours | pass | 2.9 s | 8,087 MiB |
| C | Changed | 750 | 3 hours | pass | 0.8 s | 6,946 MiB |
| C | Changed | 800 | 3 hours | pass | 0.9 s | 7,325 MiB |
| C | Changed | 800 | 3 hours | pass | 0.8 s | 7,327 MiB |

The failed run saved every message, but 25 of its 153,850 commands took over 3 seconds to finish. No run lost a message, left a command unanswered or stored a message under the wrong server.

Read these with care:

- **The two runs at 800 are not independent repeats.** They ran together with the run at 750, under the same outside load. They show one good period, not two.
- **These runs do not show the limit of the changed setup.** 900 passed beside the 850 that failed, so a run near the limit can go either way.
- **800 was not compared with 850 under equal conditions.** Before group C, I corrected how bots are spaced at start and rebuilt the bot, the test program and the container image. The shared machine was also less busy: its median load was 13 during group C and 24 during group B.
- **None of these runs had 800 beside today's setup.** Groups A and B have both setups, at 850 and 900.
- **They do not show the limit of today's setup either.** None of these eight runs tried it above 150. One earlier run at 160 ran out of memory after 25 minutes. It used an earlier version of the test with bots that were not full size, beside six other runs. It suggests a limit near 150 but isn't part of the table.

[`provenance.md`](provenance.md) has the start times, which runs overlapped, which builds were used and what was not recorded. No checksum of the bot was stored for any of these runs.

## The changed setup

The difference is in how the bots are run. Both setups use a bot built from the same source. Nothing here is deployed.

1. **One PgBouncer in front of Postgres.** Each bot keeps about 10 database connections open, nearly all idle, and each costs about 2 to 3 MiB. With PgBouncer, 800 bots shared about 40.
2. **One memory arena and one worker thread per bot.** This takes a bot from about 12 MiB to 7.3.
3. **One bot starts every half second.** Every 15 minutes, each bot runs a cleanup that blocks saving for every server in the database. Bots that start together also clean up together.

The third step came from a failure. At 1,100 servers without it, one run passed an hour, and a later one lost every bot after about 15 minutes. In the bots' logs, which were not kept, the cleanups had queued for up to 9.7 seconds, and a bot stops when it can't save its place within 5.

## What probably limits it

This part is reasoning from the runs, not a measured limit.

Both setups came close to the limit of 8,192 MiB. The highest memory sampled was 8,036 MiB for today's setup at 150 servers, and 8,087 MiB for the changed setup at 900. The changed setup also failed once on slow commands, at 850. TWO Bot is built for one Discord server per process ([ADR 0001](../../docs/adr/0001-discord-framework.md)), so more servers means more processes.

100 times 150 is 15,000 servers, or 0.55 MiB each. One bot process needs about 7.3. The changed setup also used 0.64 to 0.86 cores per 1,000 servers, so 15,000 would need about 10 to 13 cores. Getting there means one process that serves many Discord servers and does less than half of the work for each. That is a redesign, so I stopped here.

The slow commands probably come from the 15-minute cleanups. In the bots' logs, the slowest cleanup took 3.9 seconds in the failed run at 850 and 1.1 in the runs at 800. Those logs were not kept.

## How it was measured

- One container holds the bots, Postgres and PgBouncer, limited to 4 cores and 8 GiB with no swap and no outside network. A second container plays Discord. It used under 0.05 cores, so it was not the limit.
- Every server has 107 members, 8 text channels and the same traffic each minute: 6 messages, 1 `/rank`, 1 voice join and 1 voice leave. That is 12,960 events a day. ADR 0001 expects "low thousands".
- **Bots start at full size.** A bot remembers the last 100 messages of each channel, so at this traffic it grows for about 5 hours. I found that by playing the traffic 10 times faster. Each one first gets 1,800 messages from other bots, which fill that memory and earn no XP. In the three-hour runs, memory rose by at most 3 MiB over the last hour.
- A run passes when 95% of commands get a first response within 150 ms, no command takes over 3 seconds to answer or finish, no event takes over 3 seconds to save, and there are no errors, lost messages, wrong-server rows or out-of-memory kills.

Groups A and B ran both setups at the same time. 95% of commands got a first response within 5.5 and 6.4 ms today, and within 6.0 to 7.4 ms in the changed setup. So replies are no faster.

## What the separation checks cover

People belong to several servers at once, so a mix-up between servers is possible.

**Stored messages are checked exactly.** Every one is counted against the server, member and channel it was sent to.

**`/rank` replies are only partly checked.** The test looks at three things:

- **Address:** the finished reply uses the application ID of the server that asked. The first response is matched by its token only.
- **Format:** the reply contains `Rank **`.
- **Upper bound:** when the reply says "of N" members, N is not more than the messages sent in that server so far, or its 107 members.

It does not check that the rank, XP or member count is right for that server. A reply with another server's numbers would pass if they were small enough. So these runs do not prove that replies never mix servers.

Requests to Discord that name another server's guild, channel or application also fail a run.

I tried the checks in two runs with 4 servers. The run failed when I moved one stored message to another server, and when I made `/rank` fail in the database. Those runs are not stored.

## Earlier numbers that did not hold

I first reported 1,100 servers, or 7.3 times. The bots in those runs had not finished growing. A three-hour run at 1,100 ran out of memory after 91 minutes.

I then reported 850, or 5.7 times. My check covered the first response but not when a command finished, so it missed the 25 slow ones. I then applied that rule to every stored run.

[`results.jsonl`](results.jsonl) has these runs, including the failed ones. It leaves out early trials of the test itself. The `stage` field says how each run was measured:

| `stage` | Bots at full size | Checks |
|---|---|---|
| `final` | yes | all of the above |
| `growing` | no | all of the above |
| `first` | no | missed a failed `/rank` and some messages stored under the wrong server |
| `disturbed` | no | all of the above, but not counted: other work had used up the shared machine's memory |

## Bug found on the way

An XP award and a cleanup can deadlock, which stops the bot that made the award. The failing test and the fix are already in `main` ([#3511](https://github.com/TogetherWeOwn/two-bot-next/pull/3511)). By the build records, every full-size run used a bot with that fix. The `first` runs that name the bot `today` did not have it.

## What this does not show

- **Servers with more channels.** A bot's memory grows with the number of active channels. These servers have 8, so real ones with more would fit fewer to a machine.
- **Other features.** The traffic covers messages, `/rank` and voice. Music, feeds and Steam jobs were off.
- **A separate database machine.** The database ran inside the same limits as the bots. Disk flushes were off, so disk speed is not part of the result.
- **Production's database.** These runs used PgBouncer only with the Postgres in this test.
- **A restart of everything at once.** Spaced starts mean 800 bots take about 7 minutes to come up.

## Run it again

You need Docker, Python 3.10 or newer and the Rust toolchain. Start in the repository root. `mktemp -d` makes a new folder that only you can open. The bot build takes about 1.5 GB there.

```sh
RUN=$(mktemp -d)
git worktree add --detach "$RUN/bot" b4742b816
(cd "$RUN/bot" && cargo build --release --locked -p two-bot)

cd tests/experiment-3457
docker build -t experiment-3457-box .
cargo build --release --locked

# Before, then after. Each needs up to 8 GiB of free memory and a little over 3 hours.
export MEASURE=10860 BOT="$RUN/bot/target/release/two-bot"
python3 run.py repeat --no-lock --run direct="$BOT"@150 --out "$RUN/before"
python3 run.py repeat --no-lock --run spaced="$BOT"@800 --out "$RUN/after"
```

`run.py` creates each `--out` folder itself. It refuses one that exists, or one inside a folder that other users can change.

Each result records the bot's checksum, UTC times and a group name. To compare setups side by side, start them together and give both the same `--group` name.

Use `started_at` and `ended_at` to tell which runs overlapped, and count only runs that don't overlap as independent repeats. The other two fields can't settle it:

- `other_boxes` is checked twice, just before the measured part and at the end of the run. It misses a run that starts and ends in between.
- `group` is the same for every run of one command, even when they ran one after another.

`MEASURE=3660` gives the one-hour version. If you stop a run by force, remove its two containers yourself. `docker ps --filter name=experiment-3457` lists them. `run.py search` looks for a setup's limit with short runs.
