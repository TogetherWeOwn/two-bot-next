# Historical results for commit `9cb782068`

> These numbers are kept as a record. They do not describe the current change. [The current results](../README.md) replace them. The scripts named below are now in the parent folder.
>
> - That commit let `/readyz` repeat a passing database login check for 10 minutes. The repeat could show a pass after the login had lost its access, so it was removed. Its share of the savings is gone too.
> - This page calls 99% out of reach. That was too strong. The stand-in below is one program that was measured, not proof of a lowest possible cost. In the hour, one of its five network samples was 94,306 bytes, under the target of 94,567. That sample had 59 of the Worker's checks instead of 60.

No. The target was missed. A smaller cut is proven and ships with this folder.
An idle bot now uses 78% less CPU time and 59% less network traffic. Memory did not change.

## Before and after

"Before" is commit `8110ad0bb`. "After" is this change. "Stand-in" is [`floor.rs`](../floor.rs), described below.
All bots sat idle through the same period on one server, with heartbeats on.
Each cell is the median, with the lowest and highest bot in brackets.

| cost | before | after | change | 99% target | stand-in |
|---|---|---|---|---|---|
| CPU seconds per hour | 2.407 (2.381 to 2.428) | 0.520 (0.519 to 0.533) | -78.4% | 0.024 | 0.011 |
| network, MB per hour | 9.457 (9.217 to 9.463) | 3.851 (3.612 to 3.856) | -59.3% | 0.095 | 0.095 |
| memory in RAM, MB | 25.99 (25.75 to 26.28) | 25.91 (25.86 to 26.17) | none | 0.260 | 1.180 |
| private memory, MB | 8.91 (8.87 to 8.91) | 8.85 (8.62 to 8.94) | none | 0.089 | 0.096 |

CPU and network come from five bots of each kind over one hour, in [`results/hour.json`](results/hour.json).
Taking the least favorable pair of bots, CPU fell 77.6% and network fell 58.2%.

Memory comes from four bots of each kind over 11 minutes, in [`results/memory.json`](results/memory.json).
The hour is no use for memory. The server was short of RAM and moved part of every bot to disk, so its numbers are lower for both versions.

Short windows flatter the change. Over two minutes it saves 85% of CPU and 84% of network, because the jobs that run every 10 minutes are missing. The hour has them.

## Why 99% is out of reach

The stand-in holds the Discord connection, sends heartbeats, and answers the Worker's two requests each minute with `ok`.
It has no TLS, database, member list, or jobs.

- **Memory.** The stand-in needs 4.5 times the target for memory in RAM. Its private memory is also over the target.
- **Network.** The stand-in uses 95,436 bytes an hour. The target is 94,567. Nearly all of it is headers for heartbeats and the Worker's requests. The real bot also needs its database and its member list. One download of the 800-member list is 233,916 bytes in this test.
- **CPU.** The stand-in is under the target, so this limit does not rule CPU out. The bot still uses 22 times the target.

This is where the rest of the cost goes, per hour:

- **The rank job** rewrites every member's rank row by row, every 10 minutes, even when no rank changed. That is 4,794 of the 6,006 database statements and 20% of the network traffic before headers. It takes about 10 ms of CPU each time, which is 12% of what is left. The code is in `crates/core/src/website_store.rs`, which open pull request #3451 changes, so this change leaves it alone.
- **Member list downloads** are up to 24% of the network traffic.
- **The compressed metrics page and `/readyz`** are 17% of it.
- **Small jobs** use most of the remaining CPU time. The settings check runs every 15 seconds, and the counters, event rooms, and Worker requests run every minute.

## What changed

- **The voice worker rests.** It woke eight times a second to look at rooms, even with no rooms. It now slows to one look every 15 seconds after 30 seconds with nothing to time. Any voice command wakes it at once. Its watchdog runs again during every look, so a stuck database read still raises the alarm.
- **`/metrics` is compressed.** The Worker reads the page every minute. It was 88 KB of text. The page and `/readyz` together now take 11 KB a minute. Callers that do not ask for gzip still get text.
- **`/readyz` repeats a passing database login check for 10 minutes.** Each check opened a new connection and sent 12 KB of SQL, once a minute. A failed or unreachable check is still repeated on every request.

## The first event after an idle spell

No slowdown showed up. The noise on this server is larger than any difference between the two versions.

| time | before | after |
|---|---|---|
| first command, after 1 hour | 9.3 ms (6.3 to 20.9) | 12.6 ms (9.9 to 86.1) |
| first voice join, after 1 hour | 55.0 ms (47.7 to 344) | 42.4 ms (32.5 to 55.7) |
| first command, 1/16 of a core | 3.4 ms (1.5 to 45.0) | 2.9 ms (1.3 to 153) |
| first voice join, 1/16 of a core | 240 ms (20.8 to 404) | 270 ms (127 to 439) |
| start to ready, 1/16 of a core | 0.88 s (0.73 to 1.90) | 0.79 s (0.56 to 1.94) |

The hour has five bots of each kind. The other rows have 14 of each, held to production's CPU limit, after three idle minutes.
A shuffle test on the medians finds no real difference. For the first command and the first voice join it gives p = 0.24 and 0.19 after the hour, and p = 0.55 and 0.58 for the 14.
Every bot answered `/readyz` with 200 after the idle spell, passed the database login check, and had no failing job.
[`results/first-event-1.json`](results/first-event-1.json) and [`results/first-event-2.json`](results/first-event-2.json) have the samples.

## Repeat it

You need Linux on x86-64, Docker with cgroup v2, and Python 3.11 or later. Pull the three images named at the top of `measure.py` first.

```sh
# In a checkout of each commit. Copy the programs to ./before and ./after.
cargo rustc --release --locked --package two-bot --bin two-bot -- -C link-arg=-Wl,-z,pack-relative-relocs

# In this folder.
rustc --edition 2021 -O -C panic=abort -C strip=symbols -o floor floor.rs
rustc --edition 2021 -C opt-level=z -C lto=fat -C panic=abort -C strip=symbols -C target-feature=+crt-static -o floor-static floor.rs

python3 measure.py --bot main=before --bot new=after --bot floor=floor --no-events floor --pods 5 --window 3600 --out hour.json
python3 measure.py --bot main=before --bot new=after --bot floor=floor-static --no-events floor --pods 4 --warmup 60 --window 660 --out memory.json
python3 measure.py --bot main=before --bot new=after --pods 7 --cpus 0.0625 --warmup 60 --window 120 --out first-event-1.json
python3 report.py hour.json
```

The first `--bot` must be a real bot, because its program prints the database permissions that the test login gets.
Run the third command twice for 14 bots of each kind. `report.py` pools the files it is given.
Database text in the saved results is cut to 70 characters.

## How it is measured

- Each bot runs in the production base image with 256 MiB of memory. It shares a sealed network with `fixture.py`, which plays Discord, PostgreSQL's address, and the Worker. That network has only a loopback interface, so nothing can reach the internet.
- CPU time is the bot container's own counter. Memory is the bot's own process. Private memory includes any part moved to disk. Neither includes the fixture or the database.
- Network traffic is the loopback counter, headers included. Everything the bot sends or receives crosses it once. The fixture reaches PostgreSQL through a Unix socket, which that counter does not see.
- The bot logs in to PostgreSQL 18 with the same limited role that production uses. The guild has 800 made-up members and one channel that creates voice rooms.
- The Worker's requests are the real ones: `/readyz`, then `/metrics`, every 60 seconds. The fixture asks for gzip in both versions. The old version ignores that.
- The jobs are the ones that [`docs/home-gate-matrix.md`](../../../docs/home-gate-matrix.md) lists as running, plus voice.

## What this does not show

- **Cloudflare.** Nothing was deployed. The gzip saving assumes that Cloudflare's runtime unpacks the reply. The repository's own copy of that runtime does.
- **TLS.** Discord and the database are plain text here. Production encrypts both, which adds bytes and CPU time to every version. The percentages in production may be lower.
- **`event_social`.** This job calls a public website, so it stays off here. This change does not touch it.
- **A busy bot.** Rooms, votes, and queued work keep the old pace, so a busy bot saves less.
- **The first voice join** is timed to the bot's first call to Discord. That call needs a real certificate, so the fixture hangs up after its first byte.

## Tried and dropped

| idea | result |
|---|---|
| One memory arena, or a lower limit for returning memory | Private memory went from 8.9 MB to between 8.4 and 8.8 MB in one-minute runs. At most 5%, so not worth a setting. |
| Send only the metrics that the alerts read | 53 KB, against 88 KB for the whole page. Compressing the whole page gives 8 KB. |
| Keep one database connection open for the 15-second settings check | Would save about 20% of the remaining database round trips, which is under 2% of the old CPU time. Not worth the code. |
| A faster gzip level | Saves 0.85 ms of CPU a minute and costs 1 KB more. It needs a new dependency entry in a lock file that another open pull request changes. |
