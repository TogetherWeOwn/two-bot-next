# How much an idle bot costs

The goal in [#3466](https://github.com/TogetherWeOwn/two-bot-next/issues/3466) was 99% less. **It was missed.** A smaller cut is proven.
An idle bot now uses 78% less CPU time and 51% less network traffic. Memory did not change.

These results are for the corrected change. An earlier version saved more, but part of that came from repeating an old database login check. [Its results](initial-change/README.md) are kept as history.

## Before and after

All bots sat idle through the same hour on one server, with heartbeats and all regular jobs running.
Each cell is the median of five bots, with the lowest and highest in brackets.

| cost | before | after | saved | 99% target |
|---|---|---|---|---|
| CPU seconds per hour | 2.992 (2.972 to 3.018) | 0.670 (0.640 to 0.684) | 2.322, 77.6% | 0.030 |
| network, MB per hour | 9.470 (9.239 to 9.473) | 4.671 (4.440 to 4.685) | 4.799, 50.7% | 0.095 |
| memory in RAM, MB | 26.62 (26.20 to 26.71) | 26.30 (26.17 to 26.83) | none | 0.266 |
| private memory, MB | 9.03 (8.86 to 9.04) | 9.00 (8.92 to 9.09) | none | 0.090 |

The rows are in [`hour.json`](results/hour.json). Taking the least favorable pair of bots, CPU fell 77.0% and network fell 49.3%.
Network has two levels in each version, because some bots downloaded the member list three times in the hour and others four times. One download is 0.23 MB.

A separate 11-minute run with four bots of each kind agrees on memory. It shows 26.23 MB before and 26.24 MB after, in [`memory.json`](results/memory.json).

## The versions

| name in the results | source | SHA-256 of the program |
|---|---|---|
| `main`, "before" | `b4742b816e016dedf33213caa86b70cd26fddac1` | `5002118df122ef44ab93d07d12bd3536fbb52d2b6c4f8cb9f42a2023a126860b` |
| `new`, "after" | `7f6bedc38b966160f8d39655387706ab030edc74` | `045e89cc3ce5db430591be625f8d027ebeb48f4e4e77bef3825a9385f14f8808` |
| `old`, the earlier version | `9cb7820688482c152479bbb9eac00c6a4d6cf5d2` | `d5ba72607c55ac7b0d6f71a555a80216dff53d4f92d90eb21a60586055badcec` |

All three were built on one server with Rust 1.100.0 and the same command. The `new` program was built just before its commit was made, from the same code without the new test.
The earlier results compared against `8110ad0bb`, so compare numbers within one page, not across the two.

**Every CPU, network, memory and first-event number on this page belongs to these three programs.** They were not measured again after two later changes: the merge with a newer `main`, and the [attendance fix](#attendance-repairs-stay-on-time) below.

## What changed

- **The voice worker rests.** The worker and its watchdog each woke four times a second. After 30 seconds with nothing to time, they look every 15 seconds, or sooner when an attendance repair is due. A voice command wakes them at once.
- **`/metrics` is compressed** when the caller asks for gzip. The Worker now asks. Each read shrinks from 88 KB to about 8 KB.
- **`/readyz` is the same as before.** It checks the database login on every request.

## The login check is always fresh

Operators read the login check on `/readyz` before they approve some migrations. The earlier version could repeat a pass for 10 minutes after the login had lost its access.
[`checks.py`](checks.py) shows it with the real programs and a real PostgreSQL login. "Approve" is what `scripts/runtime_database_access.py` tells the operator.

| step | before | earlier version | after |
|---|---|---|---|
| access granted | pass, approve | pass, approve | pass, approve |
| one privilege revoked | fail, stop | **pass, approve** | fail, stop |
| privilege granted again | pass, approve | pass, approve | pass, approve |
| login refused | unavailable, stop | **pass, approve** | unavailable, stop |
| login allowed again | pass, approve | pass, approve | pass, approve |

`/readyz` answered 200 at every step, because the check never decides readiness. [`checks.json`](results/checks.json) has the rows.
The test `a_login_that_loses_access_never_repeats_an_earlier_pass` in `crates/bot/src/server.rs` fails on the earlier version and passes now.

The same script reads `/metrics` through Cloudflare's own runtime, with and without gzip. Both pages have the same 99 metrics and the same length.

## Attendance repairs stay on time

When the bot fails to save that someone joined or left an event's voice room, a repair corrects it. Repairs run every 60 seconds.
In the `new` program, a resting worker could sleep past that time. A review found this after the hour was measured. The worker now also wakes when the repair is due.

These are 1,920 failed saves on a simulated clock, at different moments before, during and after a rest.

| | without the fix | with the fix |
|---|---|---|
| longest wait for the repair | 74.7 s | 60.0 s |
| waited more than 60 s | 354 | 0 |
| worker wake-ups in an idle hour | 240 | 240 |

The wake-ups did not change, so the fix should cost nothing at idle. That is a conclusion from the count, not a new CPU measurement.
The test `a_failed_attendance_write_is_repaired_within_a_minute_as_the_server_goes_idle` in `crates/bot/src/voice_rooms_tests.rs` keeps the worst case. The wider sweep was a one-time check and is not in this folder.

## Regular jobs

Both versions did the same work in the hour. These are runs per bot, lowest to highest.

| job | before | after |
|---|---|---|
| heartbeats to Discord | 87 to 88 | 87 to 88 |
| `/readyz`, then `/metrics` | 60 to 60 | 60 to 60 |
| fresh login checks | 60 to 60 | 60 to 60 |
| settings checks | 240 to 240 | 240 to 240 |
| member counters | 60 to 60 | 60 to 60 |
| rank rewrites | 6 to 6 | 6 to 6 |
| scheduled event reads | 6 to 6 | 6 to 6 |
| member list downloads | 3 to 4 | 3 to 4 |

## The first event after an idle spell

No slowdown showed up. The spread between bots is larger than any difference between the versions.

| time | before | after | p |
|---|---|---|---|
| first command, after 1 hour | 4.6 ms (2.1 to 78.2) | 3.7 ms (2.3 to 84.7) | 0.72 |
| first voice join, after 1 hour | 21.8 ms (18.8 to 443) | 19.7 ms (18.3 to 30.2) | 1.00 |
| first command, 1/16 of a core | 1.8 ms (1.2 to 4.9) | 2.3 ms (1.0 to 72.6) | 0.53 |
| first voice join, 1/16 of a core | 184 ms (79.5 to 402) | 240 ms (29.8 to 407) | 0.44 |
| start to ready, 1/16 of a core | 1.11 s (0.70 to 1.79) | 0.93 s (0.65 to 2.05) | 0.33 |

The hour has five bots of each kind. The other rows have 14 of each, held to production's CPU limit, after three idle minutes, in [`first-event-1.json`](results/first-event-1.json) and [`first-event-2.json`](results/first-event-2.json).
"p" comes from a shuffle test on the medians. A small value, such as 0.05, would point to a real difference.
Every bot answered `/readyz` with 200 after the idle spell and passed a fresh login check.

## A stand-in for comparison

[`floor.rs`](floor.rs) is a tiny program that only holds the Discord connection, sends heartbeats, and answers the Worker with `ok`.
It has no encryption, database, member list, or jobs.

| cost | stand-in | 99% target |
|---|---|---|
| CPU seconds per hour | 0.018 (0.016 to 0.018) | 0.030 |
| network, bytes per hour | 95,436 (94,306 to 95,436) | 94,702 |
| memory in RAM, MB | 1.23 (1.10 to 1.23) | 0.266 |
| private memory, MB | 0.098 (0.094 to 0.098) | 0.090 |

CPU and network come from five stand-ins in the same hour. Memory comes from four copies of a smaller build of it in `memory.json`.

This is one program that was measured. It does not prove that 99% is impossible.
In this hour, one of its five network samples was 94,306 bytes, just under the target. That sample had 59 of the Worker's checks instead of 60. The earlier hour also had one like it.
What it does suggest is that the network target leaves almost no room for the database and the member list. One download of the 800 made-up members is 234 KB.

## Where the rest goes

This is the average share of the 4.58 MB that is left per hour. The rest is replies from the database and smaller requests.

- **Packet headers** are 22%.
- **Member list downloads** and other Discord replies are 19%.
- **The rank job** is 17%. Every 10 minutes it rewrites every member's rank, one row at a time, even when no rank changed. That is 4,794 of the bot's 6,276 database statements. See [#3515](https://github.com/TogetherWeOwn/two-bot-next/issues/3515).
- **The fresh login check** is 16%. It sends 12 KB of SQL every minute. This change leaves it alone, because its answer has to be current.
- **The compressed metrics page and `/readyz`** are 14%.

## Found on the way

[#3525](https://github.com/TogetherWeOwn/two-bot-next/issues/3525): when the bot starts, the rank job and the retention cleanup can deadlock. The cleanup then waits 15 minutes for its next try. It happened on both versions, on 2 of 91 starts before and 3 of 91 after, all at production's CPU limit. Two of the "after" failures are in the first-event files.

## Repeat it

You need Linux on x86-64, Docker with cgroup v2, and Python 3.11 or later. Pull the three images named at the top of `measure.py` first. For `checks.py`, also run `npm ci` in `wrangler/`.
Every bot gets a CPU of its own, counting down from `--first-cpu`, or from the last CPU without it. The hour needs 15 CPUs. The other runs need CPUs 1 to 14. On a smaller server, use fewer `--pods` and a lower `--first-cpu`.

```sh
# In a checkout of each version. Use a separate target folder for each one, or
# Cargo can hand you the other version's program. Copy them to ./main, ./new and ./old.
cargo rustc --release --locked --package two-bot --bin two-bot -- -C link-arg=-Wl,-z,pack-relative-relocs

# In this folder.
rustc --edition 2021 -O -C panic=abort -C strip=symbols -o floor floor.rs
rustc --edition 2021 -C opt-level=z -C lto=fat -C panic=abort -C strip=symbols -C target-feature=+crt-static -o floor-static floor.rs

python3 checks.py --bot main=main --bot old=old --bot new=new --out checks.json
python3 measure.py --bot main=main --bot new=new --bot floor=floor --no-events floor --pods 5 --warmup 120 --window 3600 --timing-lock /tmp/experiment-timing.lock --out hour.json
python3 measure.py --bot main=main --bot new=new --bot floor=floor-static --no-events floor --pods 4 --first-cpu 14 --warmup 60 --window 660 --timing-lock /tmp/experiment-timing.lock --out memory.json
python3 measure.py --bot main=main --bot new=new --pods 7 --first-cpu 14 --cpus 0.0625 --warmup 60 --window 120 --timing-lock /tmp/experiment-timing.lock --out first-event-1.json
python3 report.py hour.json
```

Run the last `measure.py` line twice, and give `report.py` both files. `--timing-lock` holds that file's lock while events are timed, so other timed work on the server waits.
Database text in the saved results is cut to 70 characters. The results hold no real data.

## How it is measured

- Each bot runs in the production base image with 256 MiB of memory. It shares a sealed network with [`fixture.py`](fixture.py), which plays Discord, PostgreSQL's address, and the Worker. Nothing can reach the internet.
- CPU time is the bot container's own counter. Memory is the bot's own process. Neither includes the fixture or the database.
- Network traffic is the loopback counter, headers included. Everything the bot sends or receives crosses it once.
- The bot logs in to PostgreSQL 18 with the same limited role that production uses. The guild has 800 made-up members and one channel that creates voice rooms.
- The Worker's requests are the real ones: `/readyz`, then `/metrics`, every 60 seconds.
- The jobs are the ones that [`docs/home-gate-matrix.md`](../../docs/home-gate-matrix.md) lists as running, plus voice.

## What this does not show

- **Cloudflare.** Nothing was deployed.
- **Encryption.** Discord and the database are plain text here. Production encrypts both, which adds cost to every version, so the percentages there may be lower.
- **A busy bot.** Rooms, votes, and queued work keep the old pace, so a busy bot saves less.
- **`event_social`.** This job calls a public website, so it stays off here. This change does not touch it.
- **The first voice join** is timed to the bot's first call to Discord. That call needs a real certificate, so the fixture hangs up after its first byte.

## Runs with trouble

- **An hour with a memory shortage**, in [`hour-disturbed.json`](results/hour-disturbed.json). For about 90 seconds the server ran out of memory. Its kernel log confirms that. Every program on it, the stand-in included, was charged for the cleanup. The CPU totals became 28.7 s before and 17.0 s after. `report.py` finds such samples by watching the stand-in. Without those 3 of 119 samples, CPU fell from 2.76 to 0.63 s, or 77.1%. Network fell 49.4%. The main hour above was run again because of this, and it has no such samples.
- **A memory run with little free RAM**, in [`memory-low-ram.json`](results/memory-low-ram.json). The server had dropped part of the "before" program from RAM, so "before" shows 21.7 MB and "after" 26.0 MB. Private memory was the same.
- **A memory run that stopped early.** During the same shortage, one bot's fixture failed while a follow-up command was timed. The script did not save the reason, and the run was lost. It now saves both. The likely cause is the shortage. Afterwards, two runs of 12 bots answered about 24,500 commands, through the 10- and 15-minute jobs, and none was lost.

The first-event runs and the two runs with trouble used `measure.py` before it recorded memory stalls. That edit did not change how anything is measured.
