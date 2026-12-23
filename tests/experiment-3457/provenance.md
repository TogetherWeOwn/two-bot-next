# Where the stored runs came from

This page says what is known about each row of [`results.jsonl`](results.jsonl), and what is not. All times are UTC. Row 1 is the first line. All 41 runs were made on 23 December 2026.

"Started" comes from the launch log or the creation time of the run's output folder. "Written" is when its result file was saved, right after the run. The start and end of the measured part were not recorded for these runs.

## Which runs shared the machine

Groups A, B and C are names I gave to full-size runs that overlapped. They are not the `group` field described below. Runs in one group shared one host and its load, so they are not independent repeats.

### Full-size runs (`final`)

| Group | Row | Run | Measured for | Started | Written | Load at start |
|---|---:|---|---:|---|---|---:|
| A | 1 | direct 150 | 61 min | 11:13:45 | 12:16:43 | 17.0 |
| A | 2 | spaced 850 | 61 min | 11:13:45 | 12:27:31 | 17.0 |
| B | 3 | direct 150 | 181 min | 12:28:01 | 15:30:57 | 7.2 |
| B | 4 | spaced 850, failed | 181 min | 12:28:01 | 15:41:22 | 7.2 |
| B | 5 | spaced 900 | 181 min | 12:28:01 | 15:41:56 | 7.2 |
| C | 6 | spaced 750 | 181 min | 16:02:14 | 19:15:02 | 18.3 |
| C | 7 | spaced 800 | 181 min | 16:02:14 | 19:16:07 | 18.3 |
| C | 8 | spaced 800 | 181 min | 16:02:14 | 19:15:31 | 18.3 |

The machine has 32 CPU threads. Its own log, sampled every 10 minutes, shows how busy it was. These figures include the runs themselves.

| Group | Median load | Lowest | Highest |
|---|---:|---:|---:|
| A | 21 | 11 | 66 |
| B | 24 | 4 | 83 |
| C | 13 | 5 | 46 |

In groups A and B, the `spaced` runs took 10 to 11 minutes longer than the `direct` run to start and fill their bots. So the measured parts in groups A and B overlap, but don't line up. A small trial with 10 bots also ran until 11:37, during the start of group A.

### Earlier runs

| Rows | Stage | What ran together |
|---|---|---|
| 22 to 28 | `first` | Seven runs, started one after another from 00:25:10 to 00:28:02. Row 24 is the 160-server failure. It started at 00:25:34, the kernel killed its Postgres for lack of memory at 00:50:53, and its result was written at 00:51:49. |
| 19 to 21, 29 | `first` | Four runs, started from 01:03:00 to 01:05:52. |
| 30 to 35 | `first` | Six short runs, one after another from 01:06:37 to 01:23:21, beside the four above. |
| 36 to 41 | `disturbed` | Six short runs, one after another, written by 03:15:01. They ran beside two other runs of this test whose results were lost. |
| 9 to 18 | `growing` | One at a time, from 04:01:18 to 10:00:02. |

## Which programs ran

No checksum was recorded for the bot, the test program or the container image in these 41 runs. The builds have been deleted, so none can be added now. A new build's checksum would describe the new build, not these runs.

| Rows | `bot` | Built from, by the build log and Git history |
|---|---|---|
| 1 to 5, 9 to 18, 36 to 41 | `fixed` | The bot source of `b4742b816`, built by 02:58. The branch had no bot changes against that commit. Git listed no unsaved bot changes at 02:17 or 15:42. |
| 6 to 8 | `fixed` | The same source, built again by 15:59. Git listed no unsaved bot changes at 16:03. |
| 19 to 29, 31, 33, 35 | `fixed` | `8110ad0bb` plus an unsaved change to `leveling_store.rs`, built 22 December 23:45. The change had the same added and removed lines as #3511, the only difference between the two commits. |
| 30, 32, 34 | `today` | `8110ad0bb`, built 22 December 23:21, without the deadlock fix. |

So `fixed` names three separate builds.

The test program was also rebuilt several times, without checksums. Groups A and B used one build and group C another. Two things differ between them:

- **Bot starts.** Group C has a corrected start timer. After a delay, the earlier one could start several bots close together.
- **The container image.** It was built again before group C.

The test code for groups A and B was committed after they ran, as part of `59f157c82`. The code for group C was committed as part of `49901470b`.

## Edits to the stored rows

Each row was matched to its original result file. Every row had `stage` added. The other edits are:

| Rows | Edit |
|---|---|
| 4 | `passed` changed from true to false, and a reason added. The first version of the check ignored commands that finished late. The measured numbers are unchanged. |
| 10, 26, 27 | A reason added for commands that finished late. They had already failed. |
| 12 | The reason was rewritten as "ran out of memory after 91 minutes", and the memory readings after the peak were cut. |
| 19 to 35 | The `bot` name changed from `after` to `fixed`, and from `main` to `today`. |

The original files, bot logs and launch logs are not in this repository.

## What new runs record

`run.py` now stores these with every run. The rows above don't have them.

| Field | Meaning |
|---|---|
| `bot_sha256`, `rig_sha256` | Checksums of the bot and the test program, taken from the copies that run |
| `image` | ID of the container image |
| `group` | One name for each time `run.py` is started, unless you set it with `--group`. Every run of that command shares it, including the ones `--repeat` makes one after another. The same group does not mean that runs overlapped. |
| `box`, `other_boxes` | This run's container, and other containers of this test seen in two checks: just before the measured part, and at the end of the run. A run that starts and ends between them is missed. A run that fails before the measured part has only the second check. |
| `started_at`, `measured_from`, `measured_until`, `ended_at` | UTC times. A run that fails early has no measured times. |

To find out which runs overlapped, compare `started_at` and `ended_at` across the result files. An empty `other_boxes` does not prove that a run was alone.
