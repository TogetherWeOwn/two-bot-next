# How long a song takes to start

[Issue #3456](https://github.com/TogetherWeOwn/two-bot-next/issues/3456) asks for a start that is 100 times faster, measured from the signed play request to the first audible audio frame.

**Verdict: the target is missed.** Cold starts and starts after an idle spell have a smaller gain that is proven here. The delay after a lost connection ([#3520](https://github.com/TogetherWeOwn/two-bot-next/issues/3520)) is gone whenever Discord lets the player resume. It remains when Discord does not.

Four release players took turns at a 40 ms round trip.

- `main` is `8110ad0bb`.
- `parent` is `c14eb36db`, the head of [#3479](https://github.com/TogetherWeOwn/two-bot-next/pull/3479), which this change is built on.
- `original` is `ce16d7c`, the player in [#3509](https://github.com/TogetherWeOwn/two-bot-next/pull/3509) before the fix for #3520.
- `corrected` is `a37caefb8`, the player with that fix. Later commits do not touch the player.

Each cell is a median with its range, in ms.

| Start | `main` | `parent` | `original` | `corrected` | Samples each |
| --- | ---: | ---: | ---: | ---: | ---: |
| `cold`, no player is running | 2,746 (2,551 to 2,905) | 2,723 (2,555 to 2,867) | 2,443 (2,306 to 2,548) | 2,476 (2,310 to 2,576) | 12 |
| `idle`, no request to NNTune for 95 s | 611 (610 to 627) | 613 (610 to 632) | 460 (450 to 470) | 454 (451 to 475) | 8 |
| `warm`, the last song just ended | 456 (444 to 467) | 455 (446 to 468) | 457 (445 to 468) | 455 (445 to 469) | 40 |

The next table compares the players inside each round. It shows the time that `corrected` saved in ms, as a median with its range, and the pairs that it won.

| Start | Against `main` | Against `parent` | Against `original` |
| --- | ---: | ---: | ---: |
| `cold` | 295 (78 to 425), 12 of 12 | 265 (82 to 370), 12 of 12 | -9 (-75 to 43), 3 of 12 |
| `idle` | 158 (152 to 162), 8 of 8 | 158 (156 to 179), 8 of 8 | 0 (-7 to 15), 4 of 8 |
| `warm` | -1 (-21 to 21), 17 of 40 | 0 (-20 to 19), 20 of 40 | 0 (-21 to 23), 19 of 40 |

- **Cold** is 1.11 times as fast as `main`, and **idle** is 1.35 times as fast. **Warm** did not change.
- The whole gain comes from this change. `original` alone saved 292 ms (157 to 371) against `parent` when cold and 161 ms (142 to 166) when idle, and won every pair. #3479 makes no start faster or slower here.
- The fix for #3520 made no measurable difference to these three starts. Its cold median is 9 ms behind `original`. `main` and `parent` start a song in the same way, and they differ by 9 ms (-5 to 54) too.
- The cold gain depends on luck. The new player signs in to Discord during the time between its own start and its first command. That was 103 to 383 ms for `corrected`, because the container SDK looks for the player only every 300 ms. The round with 103 ms saved 78 ms against `main`.

## A lost connection no longer costs a sign-in

The player signs in to Discord before its first command arrives. In `original`, a connection that closed in that time was thrown away, and the next command signed in again. Discord allows one sign-in every 5 s, so that command waited for the rest of the 5 s. `corrected` resumes the session instead. [A resume is not a sign-in](https://docs.discord.com/developers/events/gateway#resuming), so it does not wait.

In each run the first request is refused, and an allowed one follows. The table shows the time from the allowed request to audio in ms, as a median with its range over 8 runs for each player.

| What happened first | `main` | `parent` | `original` | `corrected` |
| --- | ---: | ---: | ---: | ---: |
| Connection kept, 3 s after the refusal | 1,048 (1,012 to 1,087) | 1,028 (1,008 to 1,078) | 650 (646 to 658) | 651 (644 to 662) |
| Connection lost, 1 s after the refusal | 1,024 (1,011 to 1,089) | 1,031 (1,011 to 1,080) | 4,567 (4,429 to 4,711) | 655 (645 to 660) |
| Connection lost, 3 s after the refusal | 1,060 (1,032 to 1,101) | 1,021 (1,012 to 1,035) | 2,592 (2,448 to 2,699) | 654 (643 to 669) |
| Connection lost, 5 s after the refusal | 1,026 (1,012 to 1,093) | 1,022 (1,012 to 1,082) | 976 (972 to 984) | 655 (648 to 663) |
| Sign-in unused for 10 s, 12 s after the refusal | 1,028 (1,012 to 1,083) | 1,020 (1,008 to 1,111) | 974 (970 to 999) | 980 (971 to 1,004) |
| Connection lost and the session expired, 3 s after the refusal | 1,049 (1,011 to 1,082) | 1,019 (1,009 to 1,069) | 2,579 (2,437 to 2,691) | 2,578 (2,427 to 2,699) |
| Connection lost and the resume never answered, 3 s after the refusal | 1,022 (1,013 to 1,081) | 1,023 (1,013 to 1,118) | 2,562 (2,428 to 2,694) | 2,578 (2,452 to 2,741) |

- **Resumed.** After a lost connection, `corrected` starts as fast as if nothing was lost. It beat both `main` and `parent` in all 24 rounds, by 348 ms or more, and signed in only once.
- **Not resumed, still slower than `main`.** If Discord ends the session or never answers, `corrected` has to sign in again and wait for the 5 s limit. It then started 1,521 ms (1,356 to 1,637) and 1,547 ms (1,430 to 1,729) later than `main`, and lost all 16 pairs. That is the same as `original`. The sooner the command comes, the longer the wait. `original` was about 3.5 s behind `main` for a command after 1 s, so `corrected` should be too when it cannot resume. That case was not run.
- **Unused.** After 10 s the early sign-in is dropped, so little of the gain is left. The 54 ms saved is close to the noise between `main` and `parent`, which reached 72 ms.
- **Sign-in limit.** No player signed in twice within 5 s. The closest two were 5,000.2 ms apart.
- **One join.** In all 224 runs the refused request stayed silent. The allowed one caused exactly one join and one play, with the same audio in order.
- **A stop while the player waits to sign in.** `original` still joined the channel after the stop, in 3 of 3 runs. `corrected` never joined, in 3 of 3 ([`stopped.jsonl`](results/stopped.jsonl)).

## Refusals, joins and sound

Refusals and the allowed requests that follow them are counted apart.

| Count for each player | `main` | `parent` | `original` | `corrected` |
| --- | ---: | ---: | ---: | ---: |
| Refusals with no join, no play and no audio (`refused`) | 6 of 6 | 6 of 6 | 6 of 6 | 6 of 6 |
| Allowed follow-ups that play (`refused`) | 3 of 3 | 3 of 3 | 3 of 3 | 3 of 3 |
| Refusals with no join, no play and no audio (`recovery`) | 56 of 56 | 56 of 56 | 56 of 56 | 56 of 56 |
| Allowed follow-ups with one join and one play (`recovery`) | 56 of 56 | 56 of 56 | 56 of 56 | 56 of 56 |
| Pause when the voice connection closes during a song (`cut`, 8 runs) | 329 to 337 ms | 330 to 340 ms | 207 to 217 ms | 210 to 221 ms |
| Longest gap between packets in a 60 s song (`song`, 2 runs) | 23.3 ms | 23.1 ms | 24.9 ms | 22.9 ms |

- **Refused requests.** `refused` holds 24 refusals and 12 allowed follow-ups. The second run below had three players, so it holds 18 refusals and nine allowed follow-ups.
- **Same audio.** Each player sent the same 3,000 packets of the 60 s song in order, 723,146 bytes with SHA-256 `5a289aa99c1bb07a...`. No gap was over 40 ms.
- **Resumed audio.** After the voice connection closed during a song, each player resumed once and sent the same bytes in the same order as an uncut song.
- **Player tests.** All 99 `music-worker` and `music-nntune` tests pass without a network on `corrected`. The three new ones fail without the fix ([`tests.txt`](results/tests.txt)). They cover a resume, a fall back to a new sign-in, and a player that is not needed.

## An older fault (#3521)

If Discord closes the connection between sign-in and join, the song never starts. This change does not cause it and does not fix it. It is tracked in [#3521](https://github.com/TogetherWeOwn/two-bot-next/issues/3521).

It happened in 12 of 12 runs, 3 for each player, `main` included. The player itself gave up with `Err(Timeout)`, 12.1 to 13.0 s after the request, so the bench did not run out of time. In each run the join went to a connection that Discord had already closed. The player resumed the session once, but nothing sent the join again, and its own 10 s limit for a join ended it.

## Why 100 times is out of reach

A cold start takes about 2.7 s on `main`, so the target is 27 ms. The container alone needs about 1.5 s before the player's first instruction runs. That boot time is an assumption, but the target would fail even without it. In the first run below, each added millisecond of round trip added about 14 ms to a cold start. So it waits for about 14 round trips, one after another.

A warm start takes about 460 ms, so the target is 4.6 ms. That is shorter than one 20 ms audio frame, and shorter than one packet's trip over a 40 ms network.

Discord sets the order of the voice handshake, and each step needs the answer to the one before it. In the new players the voice handshake and the first NNTune download end at about the same time, so a further cold gain has to shorten both.

## What changed in the player

1. **Voice messages leave at once.** The kernel held each small message back until Discord acknowledged the last one. The WebSocket library never turns that off (`TCP_NODELAY`). `voice.rs` now does it before the TLS handshake.
2. **The player signs in to Discord while its first command is on its way.** It used to wait for the command. It still joins only after it accepts one. A sign-in that is unused for 10 s is dropped and made again for the command.
3. **A connection that is lost in that time is resumed.** The player tries once, for 2 s at most. If that fails, it signs in again for the command, and Twilight's queue keeps the sign-ins 5 s apart.
4. **A song that is stopped during a sign-in no longer brings the bot into the channel.**
5. **NNTune connections stay open for 350 s without a request, not 90 s.** A song that follows a longer one no longer starts with new TCP and TLS handshakes. [Cloudflare closes an idle connection after 400 s](https://developers.cloudflare.com/fundamentals/reference/connection-limits/).

After a refused cold request, the bot can show as online for up to 10 s.

## How it is measured

`run.sh` starts two containers that share one private network. It stops unless loopback is the only interface and there is no route out, so no player can reach the real Discord or NNTune. The builds and the tests have no network either.

One container holds the player with production's limits, 1/4 CPU and 1 GiB. The other runs these parts:

- `worker.mjs` runs the real Worker code and the real container SDK, on a stand-in for the Workers runtime.
- `services.mjs` stands in for Discord's gateway and voice server, NNTune, and two-bot. It uses real TLS, WebSocket and UDP connections. Its gateway refuses a sign-in within 5 s of the last one, and a resume replays what the player missed.
- `bench.mjs` sends the request, decrypts each voice packet, and stops the clock at the first packet that is not silence.

The kernel adds half the round trip in each direction. All players get the same songs, network, service times and boot time in each round. `orders.mjs` orders them so that each one takes each turn, and follows each other one, equally often. The Worker code (`wrangler/src`) and `Cargo.lock` are the same in all four revisions.

The recorded run used a rented cloud machine with 4 CPUs that ran nothing else. Its load was 0 or 1 at each sample. All 504 samples of `cold`, `idle`, `warm`, `recovery`, `cut` and `song` were taken under the timing lock `/tmp/experiment-timing.lock`, and they record when the lock was taken. `beside.sh` runs the rounds of `idle` and `song` side by side, and times the `idle` requests one after another.

| Player | Revision | SHA-256 of the binary |
| --- | --- | --- |
| `main` | `8110ad0bb32121f2327debb3cb2e1b23f9cb24bd` | `51f81de72631e748bdf52cbca61a9d3216b7cb3e9587c78984f57cc1fc7e6cac` |
| `parent` | `c14eb36dbcd7ce5ec5fcfa698538a7fdcbcd325b` | `fcb24e6ae7ee227250a8d1c5eb732a83bdaf8cf81e49628a8d40ab916018093d` |
| `original` | `ce16d7c4646b43ee4422a482966e7105f6da9c6a` | `57d8b90dbb5a1f716eb7f2487a364975785417a06aa75dd90ccc4c7d6a329006` |
| `corrected` | `a37caefb84643c2277f1e7ae7d5316ce919a9d75` | `06b5e6cc58b924677d94cfe7069a9195ab6193dc6b5dc37ffead535a2e164a79` |

`build.sh` makes each one from `git archive` of its revision, in an empty target folder, with the pinned Rust 1.100.0. The one difference from a production build is that the bench's own certificate authority replaces the public ones, so that NNTune's client accepts the local servers. Each new `WORK` folder gets a new authority, so a rebuild there has other hashes. That is why the first three hashes differ from those of the second run below.

### What is assumed

`THINK` in `services.mjs` holds every assumed service time. The largest are 1,500 ms ± 150 ms for the container's boot, 80 ms for Discord's sign-in, and 60 ms each for NNTune's play and range answers. They change the totals, but not the number of steps.

### What is not covered

- No live Discord, NNTune or Cloudflare. The gain in production is not measured.
- How often Discord closes an early connection, and how often it then refuses the resume.
- Other round trips than 40 ms, except in the first run.
- The 350 s limit has no unit test, because a test would have to wait 90 s. The `idle` samples show it. `main` and `parent` open three connections for the next song and the new players open none.
- The stop during a sign-in has no unit test. The `stopped` scenario shows it.
- Name lookups and real certificate chains.
- The cost of real voice encryption (DAVE). `dave.c` replaces libdave for all players.

## Repeat it

You need Docker, `flock`, `ffmpeg`, `openssl`, `jq`, a C compiler and Node 24. Install the Worker's packages first with `npm ci --prefix wrangler`. The builds have no network, so run `cargo fetch --locked` first too.

```sh
export WORK=$(mktemp -d)
cd tests/experiment-3456
./build.sh 8110ad0bb main
./build.sh c14eb36db parent
./build.sh ce16d7c original
./build.sh a37caefb8 corrected
all="main parent original corrected"
for n in 0-3 4-7 8-11; do ./run.sh cold 12:$n 40 $all; done > cold.jsonl
for n in 0-1 2-3 4-5 6-7; do ./run.sh warm 8:$n 40 $all; done > warm.jsonl
for n in 0-3 4-7; do ./beside.sh idle 8:$n $all; done > idle.jsonl
for n in 0-1 2-3 4-5 6-7; do ./run.sh recovery 8:$n 40 $all; done > recovery.jsonl
for n in 0-3 4-7; do ./run.sh cut 8:$n 40 $all; done > cut.jsonl
for n in 0-0 1-1; do ./beside.sh song 2:$n $all; done > song.jsonl
./run.sh refused 1 40 $all > refused.jsonl
./run.sh stopped 3 40 $all > stopped.jsonl
./run.sh dropped 3 40 $all > dropped.jsonl
node report.mjs cold.jsonl
```

`12:0-3` means rounds 0 to 3 of 12. Each call holds the timing lock once. The recorded calls mixed the scenarios, so that no scenario ran in one block. `refused`, `stopped` and `dropped` count effects and are not timed, so they ran side by side without the lock.

`./build.sh a37caefb8 corrected test` runs that revision's player tests. `node report.mjs results/<file>.jsonl` prints the summary of a recorded run. [`results/`](results) has every sample of this run, [`builds.jsonl`](results/builds.jsonl) has the source trees and hashes, and [`tests.txt`](results/tests.txt) has the player tests before and after the fix.

## Earlier data, kept apart

The verdict above uses neither of these runs.

[`results/a452cdc14/`](results/a452cdc14) is the second run. It compared `main`, `parent` and `original`, which it calls `head`, on a server that was busy with other builds. All its timed samples held the lock that the timing runs on that server share. It found the delay of #3520 in 3 of 3 runs, 2,525 to 2,722 ms against 1,035 to 1,089 ms on `main`. Its `stopped.jsonl` holds two cold rounds of a try that a fault in the harness ended.

| Start at 40 ms | `main` | `parent` | `head` then | Saved by `head` against `parent`, median (range) | Pairs won |
| --- | ---: | ---: | ---: | ---: | ---: |
| `cold` | 2,755 ms | 2,744 ms | 2,506 ms | 278 ms (93 to 497) | 12 of 12 |
| `idle` | 613 ms | 614 ms | 456 ms | 160 ms (138 to 164) | 6 of 6 |
| `warm` | 457 ms | 456 ms | 456 ms | 0 ms (-20 to 15) | 17 of 30 |

[`results/earlier/`](results/earlier) is the first run. Its `head` was built just before the last edits to names and comments, its samples do not record the timing lock, one idle sample ran without it, and it has no `main`. Its `base` is `c14eb36db`.

| Start at 40 ms | `base` | `head` then | Saved per pair, median (range) | Pairs won |
| --- | ---: | ---: | ---: | ---: |
| `cold` | 2,711 ms | 2,431 ms | 309 ms (163 to 395) | 10 of 10 |
| `idle` | 611 ms | 452 ms | 157 ms (157 to 174) | 5 of 5 |
| `warm` | 459 ms | 456 ms | 1 ms (-12 to 16) | 5 of 10 |

These findings come only from the first run.

- **Other distances.** A cold start was faster in all 15 pairs at 0, 20 and 80 ms. The medians saved were 139, 229 and 350 ms.
- **Each part.** With five starts for each version, the voice change took 78 ms off the time from command to audio. Together with the early sign-in it took 336 ms off (`trial-parts.jsonl`).
- **More CPU does not help.** With 4 CPUs instead of 1/4, cold and warm starts took 2,454 ms and 456 ms (`cpu-4.jsonl`), the same as with 1/4 CPU within the noise. The player waits for the network.

## What was left alone

- **The 20 ms send clock.** A warm start waits for two ticks, one to begin the song and one to send its first frame. By calculation that is 20 ms on average. Waking the loop early would touch three files for that.
- **The Worker's own checks.** The song's length and the member's channel are looked up one after the other, about 80 ms each at 40 ms. The card and the two-bot call also run in series, and the SDK looks for the container every 300 ms. `wrangler/src/music/bot.ts` and `guild.ts` hold this code, and [#3423](https://github.com/TogetherWeOwn/two-bot-next/pull/3423) changes both. These are the next gains for a warm start.
