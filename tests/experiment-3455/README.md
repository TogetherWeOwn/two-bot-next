# Can the bot make 99% fewer database round trips?

No. This is a miss for [#3455](https://github.com/TogetherWeOwn/two-bot-next/issues/3455). At steady traffic the bot makes 22.3 database round trips per event. A 99% cut allows 0.22. Without holding events back, the largest possible cut is about 96%, even if everything except the save itself cost nothing.

There is no "after" version, because no change that keeps today's behavior can reach the target.

## What was measured

The unmodified release bot from `8110ad0bb` ran against a private PostgreSQL 18 and a made-up Discord. A proxy between the bot and the database counted every round trip until all work had drained and the bot had shut down. A round trip is one request that the bot sends and then waits on. The count includes background jobs, transaction commands, connection checks and first-time statement preparation. No statement failed, so there were no retries to count.

| Traffic | Events | Round trips, three runs | Per event | 99% cut allows | Must keep at least | Largest possible cut |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Quiet: one event at a time, 18 kinds | 18 | 500 to 507 | 28 | 5 | 16 | 96.8% |
| Steady: 32 events a second | 960 | 21,450 to 21,455 | 22.3 | 214 | 813 to 899 | 95.8% to 96.2% |
| Bursts: 48 events at once | 960 | 21,327 to 21,427 | 22.3 | 214 | 20 | not limited by this |
| Idle: 39.5 seconds | 0 | 45 or 46 | | | | |

Steady and burst traffic use the event mix from `crates/bot/examples/pipeline_capture_bench.rs`. Repeated runs saved the same rows and made the same Discord calls. `compare` ignores clock times, voice durations and generated IDs.

One extra burst run checked the proxy against PostgreSQL's own statement log. Both counted 9,984 executed statements and 4,786 transaction commands. That log does not show connection checks or statement preparation.

## Why 99% is out of reach

The bot saves its place in Discord's event stream after each event. The comment at the top of `crates/bot/src/gateway.rs` says that a failed save stops the bot, so its saved place never gets ahead of unsaved work.

Two events can share one save only if the second is already waiting when the bot saves the first. "Must keep at least" counts the events that arrived after the previous event was already saved. Each of those needs a round trip of its own. A faster bot would save sooner, so the count would rise.

The real limit is lower. `crates/cutover/src/gateway_funnel_commit.rs` requires the commit to be a separate step, so that a bot killed before the commit saves nothing. That makes two round trips per save. The largest possible cut is then about 94% for quiet traffic and 92% for steady traffic.

Reaching 99% means holding events back until several can share a save. At 32 events a second, with two round trips per save, each save needs about 9 events. That is a wait of about 0.3 seconds. At one event every 10 seconds, the wait is about 90 seconds. During that wait, saved XP and activity are out of date. These waits are arithmetic, not measurements.

This limit does not rule out 99% for bursts. Nobody has built or tested that.

## Where the round trips go

This is the first steady run. `results.json` has the same breakdown for every run.

| Work | Times | Round trips | Each time |
| --- | ---: | ---: | ---: |
| Community facts | 870 | 6,950 | 8.0 |
| XP | 540 | 5,864 | 10.9 |
| Save progress, messages and voice | 840 | 4,200 | 5.0 |
| Save progress, edits, deletes, joins and updates | 90 | 1,243 | 13.8 |
| Scheduled event voice time | 301 | 928 | 3.1 |
| Join and leave jobs | 61 | 184 | 3.0 |
| Captured rows, written in batches | 29 | 180 | 6.2 |
| Everything else | 587 | 1,901 | 3.2 |

Of the 21,450 total, 6,634 (31%) are connection checks. SQLx sends one when it takes a connection from the pool and one when it returns it.

Smaller cuts are possible. The clearest is `record_fact` in `crates/core/src/community_store.rs`, which uses 8 round trips to add one row. Nobody has built or tested a smaller version.

## Repeat it

You need Linux with unprivileged user namespaces, util-linux 2.39 or later, PostgreSQL 18, OpenSSL and Python 3.12. The bot runs in a network namespace with no outside access.

```bash
export WORK=$PWD/target/experiment-3455 PGDATA=/dev/shm/experiment-3455
tests/experiment-3455/build.sh "$WORK/two-bot"
for shape in each paced burst idle; do
  for run in 1 2 3; do
    python3 tests/experiment-3455/measure.py run --bot "$WORK/two-bot" --shape $shape --out "$WORK/$shape-$run.json"
  done
done
python3 tests/experiment-3455/measure.py compare "$WORK/paced-1.json" "$WORK/paced-2.json"
python3 tests/experiment-3455/measure.py summarize --out "$WORK/results.json" "$WORK"/{each,paced,burst,idle}-{1,2,3}.json
rm -r "$WORK" "$PGDATA"
```

`each` is quiet traffic and `paced` is steady traffic. To test another version of the bot, build it with `build.sh OUT CHECKOUT` and pass it to `--bot`.

## Limits of this test

- Capture and voice switches are all on. Production sets some of them outside this repository, so its count per event can differ.
- The database is on the same machine. Distance adds time to each round trip but does not remove any.
- An overloaded server can stop a run. The bot stops when more than 64 events are waiting, and the script then reports that the bot stopped.
- With its files on the ext4 disk, PostgreSQL twice failed with "unexpected data beyond EOF", which its own hint blames on the kernel. Those runs were discarded. The published runs keep the database in memory and had no failures.
