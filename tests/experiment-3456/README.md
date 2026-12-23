# How long a song takes to start

[Issue #3456](https://github.com/TogetherWeOwn/two-bot-next/issues/3456) asks for a start that is 100 times faster, measured from the signed play request to the first audible audio frame.

**Verdict: the target is missed.** Two of the three starts have a smaller gain that is proven here. One rare failure now costs more time than before.

Three release players took turns at a 40 ms round trip.

- `main` is `8110ad0bb`.
- `parent` is `c14eb36db`, the head of [#3479](https://github.com/TogetherWeOwn/two-bot-next/pull/3479), which this change is built on.
- `head` is `ce16d7c`, the last commit of [#3509](https://github.com/TogetherWeOwn/two-bot-next/pull/3509) that touches the player.

Each cell is a median with its range, in ms.

| Start | `main` | `parent` | `head` | Samples each |
| --- | ---: | ---: | ---: | ---: |
| `cold`, no player is running | 2,755 (2,545 to 2,894) | 2,744 (2,544 to 3,001) | 2,506 (2,263 to 2,608) | 12 |
| `idle`, no request to NNTune for 95 s | 613 (609 to 630) | 614 (609 to 633) | 456 (450 to 474) | 6 |
| `warm`, the last song just ended | 457 (446 to 466) | 456 (444 to 469) | 456 (446 to 476) | 30 |

The next table compares the players inside each round. It shows the time saved in ms, as a median with its range, and the pairs that the newer player won.

| Start | #3479 alone (`main` to `parent`) | This change alone (`parent` to `head`) | Both (`main` to `head`) |
| --- | ---: | ---: | ---: |
| `cold` | -2 (-115 to 38), 4 of 12 | **278 (93 to 497), 12 of 12** | 263 (96 to 383), 12 of 12 |
| `idle` | -3 (-5 to 18), 2 of 6 | **160 (138 to 164), 6 of 6** | 159 (138 to 177), 6 of 6 |
| `warm` | 0 (-5 to 17), 15 of 30 | 0 (-20 to 15), 17 of 30 | 0 (-20 to 19), 16 of 30 |

- **Cold** is 1.10 times as fast as `main`, and **idle** is 1.34 times as fast. **Warm** did not change.
- The whole gain comes from this change. #3479 does not make a start faster or slower here.
- `main` and `parent` start a song in the same way, so the difference between them shows the noise. It reached 115 ms in one cold round, more than the smallest cold gain of 93 ms. The cold gain still stands, because `head` won all 12 rounds against both.
- The cold gain depends on luck. The new player signs in to Discord during the time between its own start and its first command. That was 114 to 389 ms, because the container SDK looks for the player only every 300 ms. The round with 114 ms saved 96 ms against `main`, and the round with 389 ms saved 376 ms.

Every timed sample was taken under the timing lock that all timing runs on this machine share, and records when the lock was taken. The machine was still busy with other builds. Its load was 7 to 114 on 32 cores, so the pairs say more than the medians.

## Failures, recovery and sound

| Check, 3 runs each at 40 ms | `main` | `parent` | `head` |
| --- | ---: | ---: | ---: |
| Request to audio, 3 s after a refused one | 1,028 to 1,092 ms | 1,044 to 1,061 ms | 648 to 672 ms |
| Request to audio, 12 s after a refused one | 1,059 to 1,068 ms | 1,019 to 1,080 ms | 981 to 990 ms |
| **Request to audio, 3 s after a refused one, and Discord closed the early sign-in** | 1,035 to 1,089 ms | 1,067 to 1,076 ms | **2,525 to 2,722 ms** |
| Pause when the voice connection closes during a song | 331 to 334 ms | 327 to 343 ms | 208 to 213 ms |
| Discord's connection closes between sign-in and join | no audio | no audio | no audio |

- **Regression.** If Discord closes the early sign-in and a command follows within 5 s, `head` starts about 1.6 s later than `main`. Discord allows one sign-in every 5 s, so the second one waits. The wait can reach about 5 s. The song still plays. `main` and `parent` have no early sign-in to lose.
- **An older fault.** If Discord's connection closes between sign-in and join, the song never starts. This happens on `main` too, in 3 of 3 runs, and this change does not fix it.
- **Refused requests.** All 27 checks pass, 9 for each player. A refused request gets its 403 or 503 and causes no join, no play and no audio. The next allowed request plays.
- **Same audio.** A 60 s song gives the same 3,000 packets in order from each player in both runs, 723,146 bytes with SHA-256 `5a289aa99c1bb07a...`. The longest gap between packets is 27.5 ms on `main`, 26.8 ms on `parent` and 25.8 ms on `head`.
- **Resumed audio.** After the voice connection closes during a song, all three players resume once and send the same bytes in the same order as an uncut song.
- **Player tests.** The `music-worker` and `music-nntune` tests pass without a network, 94 on `main`, 94 on `parent` and 97 on `head` ([`tests.txt`](results/tests.txt)).

## Why 100 times is out of reach

A cold start takes about 2.5 s here, so the target is 25 ms. The container alone needs about 1.5 s before the player's first instruction runs. That boot time is an assumption, but the target would fail even without it. In the earlier run below, each added millisecond of round trip added about 14 ms to a cold start. So it waits for about 14 round trips, one after another.

A warm start takes about 460 ms, so the target is 4.6 ms. That is shorter than one 20 ms audio frame, and shorter than one packet's trip over a 40 ms network.

Discord sets the order of the voice handshake, and each step needs the answer to the one before it. In `head` the voice handshake and the first NNTune download end at about the same time, so a further cold gain has to shorten both.

## What changed in the player

1. **Voice messages leave at once.** The kernel held each small message back until Discord acknowledged the last one. The WebSocket library never turns that off (`TCP_NODELAY`). `voice.rs` now does it before the TLS handshake.
2. **The player signs in to Discord while its first command is on its way.** It used to wait for the command. It still joins only after it accepts one. A sign-in that is lost, or unused for 10 s, is dropped and made again for the command.
3. **NNTune connections stay open for 350 s without a request, not 90 s.** A song that follows a longer one no longer starts with new TCP and TLS handshakes. [Cloudflare closes an idle connection after 400 s](https://developers.cloudflare.com/fundamentals/reference/connection-limits/).

After a refused cold request, the bot can show as online for up to 10 s.

## How it is measured

`run.sh` starts two containers that share one private network. It stops unless loopback is the only interface and there is no route out, so no player can reach the real Discord or NNTune. The builds and the tests have no network either.

One container holds the player with production's limits, 1/4 CPU and 1 GiB. The other runs these parts:

- `worker.mjs` runs the real Worker code and the real container SDK, on a stand-in for the Workers runtime.
- `services.mjs` stands in for Discord's gateway and voice server, NNTune, and two-bot. It uses real TLS, WebSocket and UDP connections.
- `bench.mjs` sends the request, decrypts each voice packet, and stops the clock at the first packet that is not silence.

The kernel adds half the round trip in each direction. All three players get the same songs, network, service times and boot time in each round, and the rounds go through every order of the players. The Worker code (`wrangler/src`) and `Cargo.lock` are the same in all three revisions.

| Player | Revision | SHA-256 of the binary |
| --- | --- | --- |
| `main` | `8110ad0bb32121f2327debb3cb2e1b23f9cb24bd` | `bc2b36a8fe695f25e48c93ad03ebbfd5b44b6240ea14d4616a4a75b1ea09d52b` |
| `parent` | `c14eb36dbcd7ce5ec5fcfa698538a7fdcbcd325b` | `ab683bfb120977281b57c61672922b5886d726a028bfd4e90099f5e2645bd036` |
| `head` | `ce16d7c4646b43ee4422a482966e7105f6da9c6a` | `e6b8e36e6fe00fc14e0cf1521e32032367279eb7de874c22917170effbbe39dc` |

`build.sh` makes each one from `git archive` of its revision, in an empty target folder, with the pinned Rust 1.100.0. The one difference from a production build is that the bench's own certificate authority replaces the public ones, so that NNTune's client accepts the local servers. Each new `WORK` folder gets a new authority, so a rebuild there has other hashes.

### What is assumed

`THINK` in `services.mjs` holds every assumed service time. The largest are 1,500 ms ± 150 ms for the container's boot, 80 ms for Discord's sign-in, and 60 ms each for NNTune's play and range answers. They change the totals, but not the number of steps.

### What is not covered

- No live Discord, NNTune or Cloudflare. The gain in production is not measured.
- The final players were compared at 40 ms only.
- The 350 s limit has no unit test, because a test would have to wait 90 s. The `idle` samples show it. `main` and `parent` open three connections for the next song and `head` opens none.
- Name lookups and real certificate chains.
- The cost of real voice encryption (DAVE). `dave.c` replaces libdave for all three players.

## Repeat it

You need Docker, `flock`, `ffmpeg`, `openssl`, `jq`, a C compiler and Node 24. Install the Worker's packages first with `npm ci --prefix wrangler`. The builds have no network, so run `cargo fetch --locked` first too.

```sh
export WORK=$(mktemp -d)
cd tests/experiment-3456
./build.sh 8110ad0bb main
./build.sh c14eb36db parent
./build.sh ce16d7c head
all="main parent head"
for n in 0-3 4-7 8-11; do ./run.sh cold 12:$n 40 $all; done > cold.jsonl
for n in 0-1 2-3 4-5; do ./run.sh warm 6:$n 40 $all; done > warm.jsonl
./idle.sh $all > idle.jsonl
for n in 0-0 1-1 2-2; do ./run.sh recovery 3:$n 40 $all; done > recovery.jsonl
for n in 0-0 1-1; do ./run.sh song 2:$n 40 $all; done > song.jsonl
./run.sh refused 1 40 $all > refused.jsonl
./run.sh dropped 3 40 $all > dropped.jsonl
node report.mjs cold.jsonl
```

`12:0-3` means rounds 0 to 3 of 12. Each call holds the timing lock once, so the short calls let other timing runs in between. The recorded calls were cold, warm, idle, song, recovery, cold, warm, recovery, cold, warm, song, recovery. `refused` and `dropped` count effects and are not timed, so they run without the lock.

`./build.sh ce16d7c head test` runs that revision's player tests. `node report.mjs results/<file>.jsonl` prints the summary of a recorded run.

[`results/`](results) has every sample of the final run, and [`builds.jsonl`](results/builds.jsonl) has the source trees and hashes. A first try stopped after two cold rounds, because a fault in the harness broke its idle scenario. Those rounds are in `stopped.jsonl`. They used the same players and the lock, and `head` won both. They are not in the tables.

## Earlier data, kept apart

[`results/earlier/`](results/earlier) is from the first run of this experiment. The verdict above does not use it, for three reasons.

- Its `head` was built just before the last edits to names and comments.
- Its samples do not record the timing lock, and one idle sample ran without it.
- It has no `main`. Its `base` is `c14eb36db`, the same as `parent` above.

| Start at 40 ms | `base` | `head` then | Saved per pair, median (range) | Pairs won |
| --- | ---: | ---: | ---: | ---: |
| `cold` | 2,711 ms | 2,431 ms | 309 ms (163 to 395) | 10 of 10 |
| `idle` | 611 ms | 452 ms | 157 ms (157 to 174) | 5 of 5 |
| `warm` | 459 ms | 456 ms | 1 ms (-12 to 16) | 5 of 10 |

It points the same way as the final run. These findings come only from it.

- **Other distances.** A cold start was faster in all 15 pairs at 0, 20 and 80 ms. The medians saved were 139, 229 and 350 ms.
- **Each part.** With five starts for each version, the voice change took 78 ms off the time from command to audio. Together with the early sign-in it took 336 ms off (`trial-parts.jsonl`).
- **More CPU does not help.** With 4 CPUs instead of 1/4, cold and warm starts took 2,454 ms and 456 ms (`cpu-4.jsonl`), the same as with 1/4 CPU within the noise. The player waits for the network.

## What was left alone

- **The 20 ms send clock.** A warm start waits for two ticks, one to begin the song and one to send its first frame. By calculation that is 20 ms on average. Waking the loop early would touch three files for that.
- **The Worker's own checks.** The song's length and the member's channel are looked up one after the other, about 80 ms each at 40 ms. The card and the two-bot call also run in series, and the SDK looks for the container every 300 ms. `wrangler/src/music/bot.ts` and `guild.ts` hold this code, and [#3423](https://github.com/TogetherWeOwn/two-bot-next/pull/3423) changes both. These are the next gains for a warm start.
