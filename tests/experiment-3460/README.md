# Can the Docker images be 95% smaller?

No. The bot's own compiled code, compressed as tightly as `xz` allows, is already 3.5 times the 95% target.
A smaller cut is proven and ships with this folder: the bot image downloads 26% fewer bytes, and the music image 47% fewer.

## Sizes

All images are linux/amd64. "Before" is commit `8110ad0bb`.
Compressed bytes are what a registry stores and a host downloads. Unpacked bytes are the layers after decompression.

| image | measure | before | after | change |
|---|---|---|---|---|
| bot | compressed | 16,067,215 | 11,883,302 | -26.0% |
| bot | unpacked | 38,827,008 | 25,820,160 | -33.5% |
| bot | files | 1,255 | 35 | -97.2% |
| music | compressed | 17,630,541 | 9,347,986 | -47.0% |
| music | unpacked | 47,300,096 | 21,568,512 | -54.4% |
| music | files | 1,288 | 44 | -96.6% |

[`evidence/sizes.json`](evidence/sizes.json) breaks each image down by kind of file.

## What changed

- Both images start from an empty image and copy in only the base files that the program opens.
  Character-set converters, time zones, service tables, changelogs, and unused libraries stay out.
- The music program is stripped, like the bot already was. A deleted symbol check was the only reason it kept its symbols.
- Debug symbols are removed from `libdave.so`. Its code and data sections are byte-identical.

Nothing reads the removed files. Neither program nor `libdave.so` imports `localtime`, `tzset`, `iconv`, or `getservbyname`, and neither names a path under `/usr/share`.

Package records, copyright notices, and the license texts they name stay in the image for every package that is still there.
The bot program is the same file before and after.
The music program comes from the same source and options except the strip setting. It is not byte-identical once both are stripped: 9,524,664 bytes before, 9,540,504 after.

## Why 95% is impossible

A 95% cut leaves the bot 803,360 compressed bytes and 1,941,350 unpacked bytes.

| what is in the image | smallest size | against the compressed target |
|---|---|---|
| only the stripped bot program, `xz -9e` | 7,146,204 | 8.9 times |
| only this repository's own functions, `xz -9e` | 2,784,928 | 3.5 times |

The second row leaves out every dependency, the standard library, all data, and the whole base image.
No base image, linker, or compressor can close that gap. The bot would have to lose every dependency and more than two thirds of its own code.
The music image has the same limit. Its target is 881,527 bytes, and its program alone is 3,075,040 bytes under `xz -9e`.

[`evidence/rejected.md`](evidence/rejected.md) lists the other ideas, with their measurements.

## Both versions still work

`run.py` starts an image beside a fake Discord. They share a network that has only a loopback interface, so an image that downloaded a missing part later would fail.
All accounts and tokens are made up.

- **Bot.** The image creates its own tables in an empty Postgres 18 database, then starts again on that database.
  `/health` and `/readyz` answer 200 and every component is ready. SIGTERM ends it with exit code 0.
- **Music.** A player and a listener form an encrypted DAVE group and the player sends 55 audio frames and 5 silent ones.
  The server decrypts the transport layer of all 60, finds no gap, and the listener hears all 60.
  A production session then starts, sends a heartbeat, and exits 0 on SIGTERM.
- **Both.** The check fails if the container wrote anything to its own filesystem.

Each image ran five times, old and new in turn, on a busy shared server. All 20 runs passed.
[`evidence/runs.jsonl`](evidence/runs.jsonl) has every result.

| time | before, median (range) | after, median (range) |
|---|---|---|
| bot, start to ready | 0.76 s (0.62 to 1.85) | 0.71 s (0.53 to 1.35) |
| bot, SIGTERM to exit | 0.48 s (0.17 to 0.78) | 0.15 s (0.09 to 0.35) |
| music session, SIGTERM to exit | 0.90 s (0.36 to 2.23) | 0.27 s (0.19 to 1.02) |
| music, median gap between packets | 20.1 ms (20.1 to 20.2) | 20.2 ms (20.1 to 20.2) |

The ranges overlap, so these times show no slowdown and prove no speedup. The gain is in bytes.

## Repeat it

Build "before" and "after" with the same two commands, from a checkout of each commit:

```sh
docker build --platform linux/amd64 --tag bot:before .
docker build --platform linux/amd64 --tag music:before --file crates/music-worker/Dockerfile .
```

Then, from this folder:

```sh
python3 measure.py bot:before bot:after music:before music:after
python3 run.py bot bot:after
python3 run.py music music:after
```

`measure.py` needs a Docker daemon that uses the containerd image store. It refuses an image whose compressed layers the daemon no longer has.

For the lower limit, build the bot with its symbols and pass the program to `floor.py`:

```sh
CARGO_PROFILE_RELEASE_STRIP=none cargo build --release --locked -p two-bot
python3 floor.py ../../target/release/two-bot
```

## What this does not show

- No deployment was made, so the time that Cloudflare saves on each download is unknown.
- Only linux/amd64 was built and measured. CI builds no other platform.
- `crates/voice-probe` has its own Dockerfile. No workflow deploys it, so it is unchanged.
