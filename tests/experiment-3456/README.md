# How long a song takes to start

[Issue #3456](https://github.com/TogetherWeOwn/two-bot-next/issues/3456) asks for a start that is 100 times faster, measured from the signed play request to the first audible audio frame.

**Verdict: the target is missed. A smaller gain is proven.**

Medians at a 40 ms round trip. `base` is c14eb36db, the head of [#3479](https://github.com/TogetherWeOwn/two-bot-next/pull/3479). `head` is this change.

| Start | Before | After | Saved per pair, median (range) | Pairs won |
| --- | ---: | ---: | ---: | ---: |
| No player is running | 2,711 ms | 2,431 ms | 309 ms (163 to 395) | 10 of 10 |
| Player in the room, no request to NNTune for 95 s or more | 611 ms | 452 ms | 157 ms (157 to 174) | 5 of 5 |
| Player in the room, last song just ended | 459 ms | 456 ms | 1 ms (-12 to 16) | 5 of 10 |

- A cold start is 1.12 times as fast and a start after an idle spell is 1.35 times as fast. A start right after another song did not change.
- The player's own share of a cold start, from its first command to audio, fell from 848 ms to 550 ms.
- A cold start was also faster in all 15 pairs at 0, 20 and 80 ms. The medians saved were 139, 229 and 350 ms.
- The 60 s song has the same bytes on both sides in both runs: 3,000 packets, SHA-256 `5a289aa9...`, all in order. No gap between packets is over 25 ms.
- All 18 permission checks pass. A refused request gets its 403 or 503, and causes no join, no play and no audio. The next allowed request plays.

[`results/`](results) has every sample. The machine was busy with other work, with a load of about 30 to 60 on 32 cores, so the pairs say more than the medians. One of the ten idle samples ran without the timing lock, and its row says so.

## Why 100 times is out of reach

A cold start takes about 2.5 s here, so the target is 25 ms. The container alone needs about 1.5 s before the player's first instruction runs. That boot time is an assumption. The target would still fail if the boot took no time. Each added millisecond of round trip adds about 14 ms to a cold start, so it waits for about 14 round trips, one after another.

A warm start takes about 460 ms, so the target is 4.6 ms. That is shorter than one 20 ms audio frame, and shorter than one packet's trip over a 40 ms network.

Discord sets the order of the voice handshake, and each step needs the answer to the one before it. After these changes the voice handshake and the first NNTune download end at about the same time, so a further cold gain has to shorten both.

## What changed in the player

1. **Voice messages leave at once.** The kernel held each small message back until Discord acknowledged the last one. The WebSocket library never turns that off (`TCP_NODELAY`). `voice.rs` now does it before the TLS handshake.
2. **The player signs in to Discord while its first command is on its way.** It used to wait for the command. It still joins only after it accepts one. A sign-in that is lost, or unused for 10 s, is dropped and made again for the command.
3. **NNTune connections stay open for 350 s without a request, not 90 s.** A song that follows a longer one no longer starts with new TCP and TLS handshakes. [Cloudflare closes an idle connection after 400 s](https://developers.cloudflare.com/fundamentals/reference/connection-limits/).

In a trial with five starts for each version, the first change took 78 ms off the time from command to audio, and the first two together took 336 ms off (`results/trial-parts.jsonl`).

The new costs are small. After a refused cold request, the bot can show as online for up to 10 s. A command that arrives after those 10 s needs a second sign-in.

## How it is measured

`run.sh` starts two containers that share a private network with no way out. One holds the player with production's limits, 1/4 CPU and 1 GiB. The other runs these parts:

- `worker.mjs` runs the real Worker code and the real container SDK, on a stand-in for the Workers runtime.
- `services.mjs` stands in for Discord's gateway and voice server, NNTune, and two-bot. It uses real TLS, WebSocket and UDP connections.
- `bench.mjs` sends the request, decrypts each voice packet, and stops the clock at the first packet that is not silence.

The kernel adds half the round trip in each direction. Both players get the same songs, network, service times and boot time in each round, and they take turns to go first. `/tmp/experiment-timing.lock` keeps other timing runs on the machine away.

| Scenario | Start |
| --- | --- |
| `cold` | No player is running. |
| `warm` | The player is in the room, and its last song ended 1 s to 2 s ago. |
| `idle` | The same, after 95 s to 245 s without a request to NNTune. |
| `refused` | The member is in another channel or in none, or Discord fails the check. |
| `song` | A cold start, followed to the end of a 60 s song. |

### What is assumed

`THINK` in `services.mjs` holds every assumed service time. The largest are 1,500 ms ± 150 ms for the container's boot, 80 ms for Discord's sign-in, and 60 ms each for NNTune's play and range answers. They change the totals, but not the number of steps.

### What is not covered

- The 350 s limit has no unit test, because a test would have to wait 90 s. The `idle` scenario shows it: `base` opens two or three connections for the next song and `head` opens none.
- No live Discord, NNTune or Cloudflare. The gain in production is not measured.
- Name lookups and real certificate chains.
- The cost of real voice encryption (DAVE). `dave.c` replaces libdave for both players.

## What did not help or was left alone

- **More CPU.** With 4 CPUs instead of 1/4, the new player's cold and warm starts take 2,454 ms and 456 ms (`results/cpu-4.jsonl`), the same as with 1/4 CPU within the noise. The player waits for the network, not for its CPU.
- **The 20 ms send clock.** A warm start waits for two ticks, one to begin the song and one to send its first frame. By calculation that is 20 ms on average. Waking the loop early would touch three files for that.
- **The Worker's own checks.** The song's length and the member's channel are looked up one after the other, about 80 ms each at 40 ms. The card and the two-bot call also run in series, and the SDK looks for the container every 300 ms. `wrangler/src/music/bot.ts` and `guild.ts` hold this code, and [#3423](https://github.com/TogetherWeOwn/two-bot-next/pull/3423) changes both. These are the next gains for a warm start.

## Repeat it

You need Docker, `flock`, `ffmpeg`, `openssl`, a C compiler and Node 24. Install the Worker's packages first with `npm ci --prefix wrangler`.

```sh
export WORK=$(mktemp -d)
cd tests/experiment-3456
./build.sh c14eb36db base
./build.sh b52d888e0 head
./run.sh cold 10 40 base head > cold.jsonl
./run.sh warm 2 40 base head > warm.jsonl
./run.sh idle 5 40 base head > idle.jsonl
./run.sh refused 1 40 base head > refused.jsonl
./run.sh song 1 40 base head > song.jsonl
node report.mjs cold.jsonl
```

The arguments of `run.sh` are the scenario, the rounds, the round trips in milliseconds, and the players. `node report.mjs results/<file>.jsonl` prints the summary of a recorded run.

The recorded `head` was built just before the last edits to names and comments. The compiled code is otherwise that of `b52d888e0`.
