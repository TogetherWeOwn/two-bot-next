# Docker image size, issue 3460

**Verdict: the 95% target was missed. A smaller cut in layer bytes was measured.**
On linux/amd64, the bot image has 26.0% fewer compressed layer bytes and the music image has 47.0% fewer.
This work does not show that 95% is impossible in general, or that a deploy or restart is faster.

## Sizes

"Before" is commit `8110ad0bb`. "After" is this change.
Compressed bytes are the sum of the image's gzip layers. Unpacked bytes are the sum of the same layers after decompression.
`measure.py` reads both from `docker image save`.

| image | layer bytes | before | after | change | 95% target |
|---|---|---|---|---|---|
| bot | compressed | 16,067,215 | 11,883,302 | -26.0% | 803,360 |
| bot | unpacked | 38,827,008 | 25,820,160 | -33.5% | 1,941,350 |
| music | compressed | 17,630,541 | 9,347,986 | -47.0% | 881,527 |
| music | unpacked | 47,300,096 | 21,568,512 | -54.4% | 2,365,004 |

These are not measured downloads. None of these images was pushed to or pulled from a registry to measure it, and a host skips layers that it already has.
[`evidence/sizes.json`](evidence/sizes.json) breaks each image down by kind of file.

The two bot images hold the same program file, so the table shows only the change around it.
"Before" is the image that CI built for main in run 51032355018. "After" is this Dockerfile with that image's program copied in instead of compiled.
Both music programs were compiled from the source at `8110ad0bb`. "After" uses this change's music Dockerfile.

On 2026-12-23, all four images were built again from clean copies of both commits, with the build options under [Repeat it](#repeat-it).
Each build compiled its own program. Some unchanged earlier steps came from Docker's build cache.

| image | layer bytes | before | after | change |
|---|---|---|---|---|
| bot | compressed | 16,064,737 | 11,880,833 | -26.0% |
| bot | unpacked | 38,822,912 | 25,816,064 | -33.5% |
| music | compressed | 17,630,542 | 9,347,993 | -47.0% |
| music | unpacked | 47,300,096 | 21,568,512 | -54.4% |

The bot program is 4,088 bytes smaller here than in CI's main image, in both versions. The reason was not investigated.
[`evidence/repeat-sizes.json`](evidence/repeat-sizes.json) has the breakdown.

## What changed

- Both images start from an empty image. The Dockerfiles copy in a listed set of base files.
  Character-set converters, time zones, service tables, and changelogs stay out.
- The music program is stripped, like the bot already was. The check that needed its symbols was deleted in #3337.
- `libdave.so` is stripped. Its `.text`, `.rodata`, `.eh_frame`, `.data.rel.ro`, and `.dynsym` sections are byte-identical.

The two music programs are not identical once both are stripped: 9,524,664 bytes before, 9,540,504 after.
A search found no imports of `localtime`, `tzset`, `iconv`, or `getservby*` in either program or `libdave.so`, and no path under `/usr/share`.
The search did not cover the other shared libraries in the images.

## Why these configurations missed

The compiled bot program is larger than the target before anything else is added.

| content, compressed | bytes | against the 803,360 byte target |
|---|---|---|
| the whole bot image after this change | 11,883,302 | 14.8 times |
| the stripped bot program, `xz -9e` | 7,146,204 | 8.9 times |
| only its functions whose names mention this repository's crates, `xz -9e` | 2,784,928 | 3.5 times |

The first row comes from the size table. [`evidence/floor.json`](evidence/floor.json) has the other two, and step 7 under [Repeat it](#repeat-it) gave the same two again on 2026-12-23. They describe one compiled program and the compressors that were tried.
They are not a lower limit for every design. Other compiler settings, fewer features, or a different program were not tested.
[`evidence/rejected.md`](evidence/rejected.md) lists the other ideas that were tried.

## What the runs check

`run.py` starts an image beside a fake Discord. The containers share a network that has only a loopback interface, so nothing can be downloaded after the start.
All accounts, tokens, and audio are made up.

- **Bot.** The image creates its tables in an empty Postgres 18 database, then starts again on that database.
  `/health` and `/readyz` answer 200, and every component reports ready. SIGTERM ends it with exit code 0.
- **Music transport.** A player and a listener join one encrypted DAVE group. The player reports 55 sent audio frames, and 5 silent frames follow.
  The fake server checks the transport encryption and order of all 60 packets, and the listener counts 60 encrypted datagrams.
- **Music session.** A separate session starts, sends a heartbeat, and exits 0 on SIGTERM. It plays nothing.
- **Files.** Just before each SIGTERM, the container must have written nothing to its own filesystem.
  The check skips every change under `/etc` except `.pem` files, so it would miss a program's own write there. The player is not checked.

**This is not a playback test.** The listener reads each datagram without decrypting it, and it counts only the player's announced stream.
The fake server removes the transport encryption but not the DAVE encryption. Nothing decodes the audio or listens to it.

## Results of the runs

| round | bot before | bot after | music before | music after |
|---|---|---|---|---|
| first, original harness | 5 of 5 passed | 5 of 5 passed | **3 of 5 passed** | **4 of 5 passed** |
| final, changed harness | 5 of 5 passed | 5 of 5 passed | 5 of 5 passed | 5 of 5 passed |

**Three of the ten music runs in the first round failed.** The listener counted 59 datagrams instead of 60, twice with the old image and once with the new one.
The harness was then changed in three ways. It holds back audio, it holds back the leave message, and it waits until all 60 datagrams are sent on before it stops the listener. The final 20 runs passed.
The final round does not cancel the first one. It tests a fixed message order, and the cause of the three failures was not proven.

[`evidence/first-round.md`](evidence/first-round.md) has the surviving output, the delay experiment, the harness changes, and the list of missing raw records.
[`evidence/final-round.jsonl`](evidence/final-round.jsonl) has all 20 rows of the final round.
[`evidence/repeat-runs.jsonl`](evidence/repeat-runs.jsonl) has nine later runs that tested the steps under [Repeat it](#repeat-it).
The six without the announcement delay passed: four with the final harness and two with the first-round harness. The three with the announcement delay failed, as expected.

## Times

Both rounds ran on a busy shared server. Each cell is the median and the range in seconds.

| time | round | before | after |
|---|---|---|---|
| bot, start to ready | first | 1.00 (0.75 to 3.33) | 1.60 (0.63 to 3.31) |
| bot, start to ready | final | 0.76 (0.62 to 1.85) | 0.71 (0.53 to 1.35) |
| bot, SIGTERM to exit | first | 0.73 (0.47 to 2.48) | 0.92 (0.16 to 2.83) |
| bot, SIGTERM to exit | final | 0.48 (0.17 to 0.78) | 0.15 (0.09 to 0.35) |
| music listener, SIGTERM to exit | first | 1.65 (0.71 to 2.40), 3 runs | 0.54 (0.18 to 0.79), 4 runs |
| music listener, SIGTERM to exit | final | 0.40 (0.30 to 0.61) | 0.33 (0.15 to 0.69) |
| music session, SIGTERM to exit | first | 2.73 (1.61 to 4.36), 3 runs | 3.28 (1.38 to 5.75), 4 runs |
| music session, SIGTERM to exit | final | 0.90 (0.36 to 2.23) | 0.27 (0.19 to 1.02) |

All ranges overlap. Three of the four times also change direction between the rounds: the new image has the slower median in the first round and the faster one in the final round.
No speed difference was established.

## Repeat it

You need Docker with the containerd image store, Python 3, OpenSSL, and network access. Step 7 also needs binutils, gzip, and zstd.
Start at the root of a checkout of this change.

1. Build both versions with the same commands:

   ```sh
   git worktree add --detach ../image-size-before 8110ad0bb
   docker build --platform linux/amd64 --tag size-bot:before ../image-size-before
   docker build --platform linux/amd64 --tag size-bot:after .
   docker build --platform linux/amd64 --tag size-music:before --file ../image-size-before/crates/music-worker/Dockerfile ../image-size-before
   docker build --platform linux/amd64 --tag size-music:after --file crates/music-worker/Dockerfile .
   ```

2. Measure all four images:

   ```sh
   python3 tests/experiment-3460/measure.py size-bot:before size-bot:after size-music:before size-music:after
   ```

3. Run both versions in turn, five times. Pull Postgres first, because `run.py` gives each Docker command 60 seconds:

   ```sh
   docker pull postgres:18-alpine
   for round in 1 2 3 4 5; do
     for version in before after; do
       python3 tests/experiment-3460/run.py bot size-bot:$version
       python3 tests/experiment-3460/run.py music size-music:$version
     done
   done
   ```

4. To repeat the first round, restore its harness and run step 3 again. A failure may not appear, because it depends on timing:

   ```sh
   git apply tests/experiment-3460/evidence/first-round-harness.patch
   ```

5. To repeat the delay experiment, add its patch and run the music check three times:

   ```sh
   git apply tests/experiment-3460/evidence/announcement-delay.patch
   for run in 1 2 3; do python3 tests/experiment-3460/run.py music size-music:before; done
   ```

6. Remove both patches:

   ```sh
   git apply --reverse tests/experiment-3460/evidence/announcement-delay.patch
   git apply --reverse tests/experiment-3460/evidence/first-round-harness.patch
   ```

7. To repeat the program sizes, build the old bot with its symbols inside the Dockerfile's own build stage:

   ```sh
   docker build --platform linux/amd64 --target builder --tag size-bot:builder ../image-size-before
   docker run --name size-symbols size-bot:builder \
     cargo rustc --release --locked --package two-bot --bin two-bot -- -C link-arg=-Wl,-z,pack-relative-relocs -C strip=none
   docker cp size-symbols:/app/target/release/two-bot two-bot.symbols
   docker rm size-symbols
   python3 tests/experiment-3460/floor.py two-bot.symbols
   ```

## Limits

- None of the measured images was deployed, or pushed to or pulled from a registry. Download, deploy, and restart times on Cloudflare are unknown.
- No live Discord server, real track, or decoded audio was tested.
- Only linux/amd64 was measured.
- CI builds and smoke-tests the bot image. CI does not build the music image, so its results come from one server.
- CI's log prints Docker's storage-driver size and marks it "diagnostic only". It is not used as a result here.
- `crates/voice-probe` has its own Dockerfile. No workflow deploys it, and this change leaves it alone.
