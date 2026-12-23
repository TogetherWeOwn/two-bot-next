# How long a song takes to start

[Issue #3456](https://github.com/TogetherWeOwn/two-bot-next/issues/3456) asks for a start that is 100 times faster, measured from the signed play request to the first audible audio frame.

**Verdict: the target is missed.** A cold start is 1.04 times as fast as on `main`, and a start after an idle spell is 1.35 times as fast. A warm start did not change. The delay of [#3520](https://github.com/TogetherWeOwn/two-bot-next/issues/3520) is gone in every case that was tried, because the player no longer signs in to Discord before it accepts a command. That also gives back most of the cold gain that this change had before.

Four release players took turns at a 40 ms round trip.

- `main` is `8110ad0bb`.
- `parent` is `c14eb36db`, the head of [#3479](https://github.com/TogetherWeOwn/two-bot-next/pull/3479), which this change is built on.
- `early` is `a37caefb8`, the player that [#3509](https://github.com/TogetherWeOwn/two-bot-next/pull/3509) had before. It signs in to Discord when it starts, and resumes that session if the connection is lost.
- `deferred` is `fd3c02e67`, the player that #3509 has now. It signs in only after it accepts a command, as `main` does. Later commits do not touch the player.

Each cell is a median with its range, in ms.

| Start | `main` | `parent` | `early` | `deferred` | Samples each |
| --- | ---: | ---: | ---: | ---: | ---: |
| `cold`, no player is running | 2,747 (2,544 to 3,010) | 2,742 (2,544 to 2,953) | 2,458 (2,306 to 2,604) | 2,646 (2,487 to 2,861) | 12 |
| `idle`, no request to NNTune for 95 s | 612 (609 to 627) | 611 (608 to 624) | 452 (449 to 456) | 452 (451 to 454) | 8 |
| `warm`, the last song just ended | 456 (446 to 468) | 456 (446 to 467) | 456 (445 to 467) | 456 (445 to 470) | 40 |

The next table compares the players inside each round. It shows the time that `deferred` saved in ms, as a median with its range, and the pairs that it won.

| Start | Against `main` | Against `parent` | Against `early` |
| --- | ---: | ---: | ---: |
| `cold` | 81 (48 to 153), 12 of 12 | 77 (41 to 146), 12 of 12 | -204 (-329 to -67), 0 of 12 |
| `idle` | 159 (158 to 176), 8 of 8 | 159 (155 to 171), 8 of 8 | 0 (-4 to 4), 4 of 8 |
| `warm` | 0 (-16 to 20), 20 of 40 | 0 (-20 to 22), 21 of 40 | -1 (-18 to 20), 17 of 40 |

- **Cold** saves 81 ms, and won every pair. `main` and `parent` start a song in the same way, and one round put them 112 ms apart. So the gain is real across the rounds, but it is as small as the noise in one.
- **Early sign-in.** It is worth about 200 ms of a cold start. `early` saved 292 ms (146 to 441) against `main`. `deferred` gives that up, to never start a song later than `main` for the sake of a sign-in.
- **Idle** keeps its whole gain of 159 ms. It comes from the connections to NNTune, not from the sign-in.
- **Warm** did not change.
- #3479 alone makes no start faster or slower here.

## The player does not have to sign in early

Discord allows one sign-in every 5 s. `early` signs in before it knows that its command is allowed. If Discord then closes that connection and does not let the player resume, the next command has to wait for the rest of the 5 s ([#3520](https://github.com/TogetherWeOwn/two-bot-next/issues/3520)). `deferred` has no session to lose before it accepts a command.

In each run the first request is refused, and an allowed one follows 1, 3, 5 or 12 s later. All players get the same requests at the same times. The faults only reach `early`, because no other player has a connection at that point. The table shows the time from the allowed request to audio in ms, as a median with its range over 8 runs for each player.

| Early connection | Allowed request after | `main` | `parent` | `early` | `deferred` |
| --- | ---: | ---: | ---: | ---: | ---: |
| Kept | 1 s | 1,042 (1,019 to 1,108) | 1,039 (1,021 to 1,095) | 656 (651 to 670) | 980 (938 to 1,038) |
| Kept | 3 s | 1,079 (1,016 to 1,098) | 1,073 (1,018 to 1,092) | 651 (644 to 662) | 988 (940 to 1,032) |
| Kept | 5 s | 1,047 (1,011 to 1,233) | 1,030 (1,010 to 1,188) | 651 (643 to 674) | 967 (933 to 1,080) |
| Lost, Discord resumes it | 1 s | 1,071 (1,010 to 1,092) | 1,075 (1,021 to 1,098) | 650 (646 to 657) | 989 (935 to 996) |
| Lost, Discord resumes it | 3 s | 1,070 (1,014 to 1,195) | 1,044 (1,012 to 1,144) | 653 (647 to 684) | 973 (935 to 1,031) |
| Lost, Discord resumes it | 5 s | 1,050 (1,012 to 1,150) | 1,076 (1,010 to 1,096) | 656 (643 to 674) | 986 (967 to 1,164) |
| Lost, Discord refuses to resume it | 1 s | 1,022 (1,008 to 1,188) | 1,019 (1,011 to 1,087) | 4,595 (4,471 to 4,728) | 985 (928 to 1,018) |
| Lost, Discord refuses to resume it | 3 s | 1,042 (1,012 to 1,167) | 1,048 (1,015 to 1,104) | 2,615 (2,426 to 2,716) | 978 (936 to 1,103) |
| Lost, Discord refuses to resume it | 5 s | 1,025 (1,009 to 1,131) | 1,038 (1,012 to 1,099) | 976 (967 to 990) | 996 (926 to 1,011) |
| Lost, Discord does not answer the resume | 1 s | 1,054 (1,013 to 1,088) | 1,020 (1,011 to 1,128) | 4,594 (4,498 to 4,707) | 984 (930 to 1,026) |
| Lost, Discord does not answer the resume | 3 s | 1,073 (1,011 to 1,094) | 1,046 (1,011 to 1,096) | 2,572 (2,485 to 2,705) | 997 (936 to 1,131) |
| Lost, Discord does not answer the resume | 5 s | 1,021 (1,007 to 1,087) | 1,047 (1,009 to 1,172) | 974 (972 to 991) | 994 (930 to 1,004) |
| Dropped by `early` after 10 s unused | 12 s | 1,020 (1,009 to 1,077) | 1,031 (1,011 to 1,083) | 976 (967 to 987) | 967 (934 to 1,001) |

The next table shows what `deferred` saved against `main` in the same round, in ms, with the median, the range and the pairs won. `early` is next to it.

| Early connection | Allowed request after | `deferred` | `early` |
| --- | ---: | ---: | ---: |
| Kept | 1 s | 71 (16 to 147), 8 of 8 | 382 (364 to 447), 8 of 8 |
| Kept | 3 s | 87 (25 to 120), 8 of 8 | 421 (370 to 443), 8 of 8 |
| Kept | 5 s | 100 (15 to 153), 8 of 8 | 400 (361 to 559), 8 of 8 |
| Lost, Discord resumes it | 1 s | 82 (46 to 114), 8 of 8 | 416 (364 to 442), 8 of 8 |
| Lost, Discord resumes it | 3 s | 97 (18 to 165), 8 of 8 | 420 (366 to 527), 8 of 8 |
| Lost, Discord resumes it | 5 s | 38 (-14 to 158), 7 of 8 | 390 (361 to 490), 8 of 8 |
| Lost, Discord refuses to resume it | 1 s | 39 (22 to 213), 8 of 8 | -3,555 (-3,715 to -3,406), 0 of 8 |
| Lost, Discord refuses to resume it | 3 s | 68 (34 to 102), 8 of 8 | -1,550 (-1,703 to -1,414), 0 of 8 |
| Lost, Discord refuses to resume it | 5 s | 84 (6 to 144), 8 of 8 | 51 (21 to 143), 8 of 8 |
| Lost, Discord does not answer the resume | 1 s | 75 (39 to 97), 8 of 8 | -3,541 (-3,691 to -3,419), 0 of 8 |
| Lost, Discord does not answer the resume | 3 s | 77 (-44 to 120), 7 of 8 | -1,491 (-1,694 to -1,410), 0 of 8 |
| Lost, Discord does not answer the resume | 5 s | 49 (16 to 94), 8 of 8 | 48 (35 to 106), 8 of 8 |
| Dropped by `early` after 10 s unused | 12 s | 78 (17 to 118), 8 of 8 | 44 (35 to 107), 8 of 8 |

- **The 5 s wait is gone.** Where Discord refused or ignored the resume, `early` started about 3.5 s later than `main` after 1 s, and about 1.5 s later after 3 s. `deferred` beat `main` in 47 of those 48 rounds.
- **All cases.** `deferred` beat `main` in 102 of 104 rounds, by 78 ms in the median (-44 to 213). It lost two, by 14 and 44 ms. In both, its TLS handshake with Discord took over 100 ms longer than that of `main`. That code is the same in both players, and it runs on 1/4 CPU.
- **No early sign-in.** `deferred` signed in before the allowed request in 0 of 104 runs, and `early` in 104 of 104. Discord closed 72 of those early connections. In all 104 runs `deferred` signed in once, after it accepted the command.
- **What it costs.** When Discord keeps or resumes the early connection, `early` starts about 330 ms sooner than `deferred`.
- **Sign-in limit.** No player signed in twice within 5 s. The closest two were 5,000.6 ms apart, both from `early`.

## Refusals, stops and sound

Refusals and the allowed requests that follow them are counted apart.

| Count for each player | `main` | `parent` | `early` | `deferred` |
| --- | ---: | ---: | ---: | ---: |
| Refusals with no join, no play and no audio (`refused`) | 6 of 6 | 6 of 6 | 6 of 6 | 6 of 6 |
| Allowed follow-ups that play (`refused`) | 3 of 3 | 3 of 3 | 3 of 3 | 3 of 3 |
| Refusals with no join, no play and no audio (`recovery`) | 104 of 104 | 104 of 104 | 104 of 104 | 104 of 104 |
| Allowed follow-ups with one join and one play (`recovery`) | 104 of 104 | 104 of 104 | 104 of 104 | 104 of 104 |
| Joins after a stop that came at once (`stopped`) | 6 of 6 | 6 of 6 | 3 of 6 | **0 of 6** |
| Joins after a stop that came 0.5 s later (`stopped`) | 0 of 3 | 0 of 3 | 0 of 3 | 0 of 3 |
| Pause when the voice connection closes during a song (`cut`, 8 runs) | 331 to 336 ms | 331 to 339 ms | 205 to 225 ms | 207 to 225 ms |
| Longest gap between packets in a 60 s song (`song`, 2 runs) | 24.1 ms | 23.8 ms | 23.1 ms | 25.4 ms |

- **Refused requests.** `refused` holds 24 refusals and 12 allowed follow-ups. `recovery` adds 416 of each. The second run below had three players, so it holds 18 refusals and nine allowed follow-ups.
- **Stopped songs.** On `main` a song that is stopped during the sign-in still brings the bot into the channel, and it leaves again without a sound. `deferred` never joined after a stop. When the stop came 0.5 s later, `main`, `parent` and `deferred` had joined before it, and left.
- **Same audio.** Each player sent the same 3,000 packets of the 60 s song in order, 723,146 bytes with SHA-256 `5a289aa99c1bb07a...`. No gap was over 40 ms. All 416 allowed follow-ups have the same bytes in order too.
- **Resumed audio.** After the voice connection closed during a song, each player resumed once and sent the same bytes in the same order as an uncut song.
- **Player tests.** All 96 `music-worker` and `music-nntune` tests pass without a network on `deferred`. The test for a stopped song fails without its check ([`tests.txt`](results/tests.txt)).

## An older fault (#3521)

If Discord closes the connection between sign-in and join, the song never starts. This change does not cause it and does not fix it. It is tracked in [#3521](https://github.com/TogetherWeOwn/two-bot-next/issues/3521).

`main`, `parent` and `deferred` failed in 3 of 3 runs each. The player itself gave up with `Err(Timeout)`, 12.6 to 13.0 s after the request, so the bench did not run out of time. In each run the join went to a connection that Discord had already closed. The player resumed the session once, but nothing sent the join again, and its own 10 s limit for a join ended it. `early` failed in the same way in 2 of 3 runs. In the third, the connection closed before the command came, so the player resumed first and the song played.

## Why 100 times is out of reach

A cold start takes about 2.7 s on `main`, so the target is 27 ms. The container alone needs about 1.5 s before the player's first instruction runs. That boot time is an assumption, but the target would fail even without it. In the first run below, each added millisecond of round trip added about 14 ms to a cold start. So it waits for about 14 round trips, one after another.

A warm start takes about 460 ms, so the target is 4.6 ms. That is shorter than one 20 ms audio frame, and shorter than one packet's trip over a 40 ms network.

## What changed in the player

1. **Voice messages leave at once.** The kernel held each small message back until Discord acknowledged the last one. The WebSocket library never turns that off (`TCP_NODELAY`). `voice.rs` now does it before the TLS handshake.
2. **NNTune connections stay open for 350 s without a request, not 90 s.** A song that follows a longer one no longer starts with new TCP and TLS handshakes. [Cloudflare closes an idle connection after 400 s](https://developers.cloudflare.com/fundamentals/reference/connection-limits/).
3. **A song that is stopped during the sign-in no longer brings the bot into the channel.** The player asks just before each join.

## How it is measured

`run.sh` starts two containers that share one private network. It stops unless loopback is the only interface and there is no route out, so no player can reach the real Discord or NNTune. The builds and the tests have no network either.

One container holds the player with production's limits, 1/4 CPU and 1 GiB. The other runs these parts:

- `worker.mjs` runs the real Worker code and the real container SDK, on a stand-in for the Workers runtime.
- `services.mjs` stands in for Discord's gateway and voice server, NNTune, and two-bot. It uses real TLS, WebSocket and UDP connections. Its gateway refuses a sign-in within 5 s of the last one, and a resume replays what the player missed.
- `bench.mjs` sends the request, decrypts each voice packet, and stops the clock at the first packet that is not silence.

The kernel adds half the round trip in each direction. All players get the same songs, network, service times and boot time in each round. `orders.mjs` orders them so that each one takes each turn, and follows each other one, equally often. The Worker code (`wrangler/src`) and `Cargo.lock` are the same in all four revisions.

The recorded run used a rented cloud machine with 4 CPUs that ran nothing else. Its load was 0 to 2. All 696 samples of `cold`, `idle`, `warm`, `recovery`, `cut` and `song` were taken under the timing lock `/tmp/experiment-timing.lock`, and they record when the lock was taken. `cold`, `warm` and `cut` ran one player at a time. `beside.sh` ran the players of a `recovery` or `song` round side by side, each with its own network and 1/4 CPU, and started them 1.5 s apart. The medians of `main` and `early` are within 51 ms of those of the third run below, which took one player at a time. `beside.sh` also ran the `idle` rounds, and timed their requests one after another.

| Player | Revision | SHA-256 of the binary |
| --- | --- | --- |
| `main` | `8110ad0bb32121f2327debb3cb2e1b23f9cb24bd` | `8c7952e22a980b6fee1137def91e9880bc8220caa26fff4181ab1159535bc389` |
| `parent` | `c14eb36dbcd7ce5ec5fcfa698538a7fdcbcd325b` | `ac43a76bd8e14e280c2bed91934a83d9699b6283c3e1440b21c4394482c3b4ad` |
| `early` | `a37caefb84643c2277f1e7ae7d5316ce919a9d75` | `b674dcdef9e3e6509988bdb57b5bde670be6efe359af645e2be550b4b4c9ba18` |
| `deferred` | `fd3c02e674a5b33f0ac4f59516939d0fd667e569` | `dbe0dda83e0cd970cb7de26c276c131f7d81b5a9362edf49ede6605be1f08395` |

`build.sh` makes each one from `git archive` of its revision, in an empty target folder, with the pinned Rust 1.100.0. The one difference from a production build is that the bench's own certificate authority replaces the public ones, so that NNTune's client accepts the local servers. Each new `WORK` folder gets a new authority, so a rebuild there has other hashes. That is why the hashes differ from those of the runs below.

### What is assumed

`THINK` in `services.mjs` holds every assumed service time. The largest are 1,500 ms ± 150 ms for the container's boot, 80 ms for Discord's sign-in, and 60 ms each for NNTune's play and range answers. They change the totals, but not the number of steps.

### What is not covered

- No live Discord, NNTune or Cloudflare. The gain in production is not measured.
- Other round trips than 40 ms, except in the first run.
- The 350 s limit has no unit test, because a test would have to wait 90 s. The `idle` samples show it. `main` and `parent` open three connections for the next song and `early` and `deferred` open none.
- Name lookups and real certificate chains.
- The cost of real voice encryption (DAVE). `dave.c` replaces libdave for all players.

## Repeat it

You need Docker, `flock`, `ffmpeg`, `openssl`, `jq`, a C compiler and Node 24. Install the Worker's packages first with `npm ci --prefix wrangler`. The builds have no network, so run `cargo fetch --locked` first too.

```sh
export WORK=$(mktemp -d)
cd tests/experiment-3456
./build.sh 8110ad0bb main
./build.sh c14eb36db parent
./build.sh a37caefb8 early
./build.sh fd3c02e67 deferred
all="main parent early deferred"
for n in 0-3 4-7 8-11; do ./run.sh cold 12:$n 40 $all; done > cold.jsonl
for n in 0-1 2-3 4-5 6-7; do ./run.sh warm 8:$n 40 $all; done > warm.jsonl
for n in 0-3 4-7; do ./beside.sh idle 8:$n $all; done > idle.jsonl
for n in 0 1 2 3 4 5 6 7; do ./beside.sh recovery 8:$n-$n $all; done > recovery.jsonl
for n in 0-3 4-7; do ./run.sh cut 8:$n 40 $all; done > cut.jsonl
for n in 0-0 1-1; do ./beside.sh song 2:$n $all; done > song.jsonl
./beside.sh refused 1:0-0 $all > refused.jsonl
./beside.sh stopped 3:0-2 $all > stopped.jsonl
./beside.sh dropped 3:0-2 $all > dropped.jsonl
node report.mjs cold.jsonl
```

`12:0-3` means rounds 0 to 3 of 12. Each call holds the timing lock once. The recorded calls mixed the scenarios, so that no scenario ran in one block. `refused`, `stopped` and `dropped` count effects and are not timed.

`./build.sh fd3c02e67 deferred test` runs that revision's player tests. `node report.mjs results/<file>.jsonl` prints the summary of a recorded run. [`results/`](results) has every sample of this run, [`builds.jsonl`](results/builds.jsonl) has the source trees and hashes, and [`tests.txt`](results/tests.txt) has the player tests.

## Earlier data, kept apart

The verdict above uses none of these runs.

[`results/b709b4df7/`](results/b709b4df7) is the third run. It compared `main`, `parent`, `ce16d7c` (`original`, which gave a lost session up) and `a37caefb8` (`corrected`, which is `early` above). Resuming the session was not enough. When Discord refused or ignored the resume, `corrected` lost all 16 pairs to `main`, by 1,356 to 1,729 ms. So this run tests a player without the early sign-in.

| Third run, start at 40 ms | `main` | `parent` | `original` | `corrected` | Saved by `corrected` against `main`, median (range) | Pairs won |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `cold` | 2,746 ms | 2,723 ms | 2,443 ms | 2,476 ms | 295 ms (78 to 425) | 12 of 12 |
| `idle` | 611 ms | 613 ms | 460 ms | 454 ms | 158 ms (152 to 162) | 8 of 8 |
| `warm` | 456 ms | 455 ms | 457 ms | 455 ms | -1 ms (-21 to 21) | 17 of 40 |
| Connection lost, 3 s after a refusal | 1,060 ms | 1,021 ms | 2,592 ms | 654 ms | 408 ms (366 to 441) | 8 of 8 |
| Session expired, 3 s after a refusal | 1,049 ms | 1,019 ms | 2,579 ms | 2,578 ms | -1,521 ms (-1,637 to -1,356) | 0 of 8 |
| Resume unanswered, 3 s after a refusal | 1,022 ms | 1,023 ms | 2,562 ms | 2,578 ms | -1,547 ms (-1,729 to -1,430) | 0 of 8 |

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

These findings come only from the first run. Its `head` signed in early, so `deferred` saves less when cold.

- **Other distances.** A cold start was faster in all 15 pairs at 0, 20 and 80 ms. The medians saved were 139, 229 and 350 ms.
- **Each part.** With five starts for each version, the voice change took 78 ms off the time from command to audio. Together with the early sign-in, which is gone now, it took 336 ms off (`trial-parts.jsonl`).
- **More CPU does not help.** With 4 CPUs instead of 1/4, cold and warm starts took 2,454 ms and 456 ms (`cpu-4.jsonl`), the same as with 1/4 CPU within the noise. The player waits for the network.

## What was left alone

- **The 20 ms send clock.** A warm start waits for two ticks, one to begin the song and one to send its first frame. By calculation that is 20 ms on average. Waking the loop early would touch three files for that.
- **The Worker's own checks.** The song's length and the member's channel are looked up one after the other, about 80 ms each at 40 ms. The card and the two-bot call also run in series, and the SDK looks for the container every 300 ms. `wrangler/src/music/bot.ts` and `guild.ts` hold this code, and [#3423](https://github.com/TogetherWeOwn/two-bot-next/pull/3423) changes both. These are the next gains for a warm start.
- **An early connection without a sign-in.** The player could open its connection to Discord before the command and sign in only when it accepts one. That would save the TCP and TLS round trips of a cold start and cost no sign-in. It was not tried, because it needs a custom sign-in queue and code to keep an unused connection alive.
