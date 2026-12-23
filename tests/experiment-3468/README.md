# Faster CI for pull requests (#3468)

**Verdict: a smaller proven gain. 100 times faster is not possible here.** A pull request that no
Rust test can notice finishes in 85 s instead of 862 s, 10 times faster. A Rust change finishes in
485 s instead of 1,027 s, 2.1 times faster, and uses a third less runner time. Every check stays
required, and all 18 known failures are still caught.

## Before

`results/before.tsv` has every successful first attempt among the newest 150 runs of `ci.yml` on
22 December 2026. Elapsed is from the run's creation to the end of its last job. Runner time is
the sum of its jobs.

| Pull requests | Runs | Elapsed, median (range) | Runner time, median (range) |
| --- | ---: | ---: | ---: |
| Can change the image | 53 | 1,094 s (805 to 1,282) | 2,047 s (1,725 to 2,561) |
| Only change what the Rust jobs read | 3 | 821 s (813 to 1,040) | 1,765 s (1,760 to 2,008) |
| Neither | 39 | 1,025 s (436 to 1,239) | 1,955 s (799 to 2,242) |

`Test` decided the elapsed time. Its median was 1,040 s, against 410 s for `container smoke`,
256 s for `Lint` and 214 s for `Build and Typecheck`.

## After

Each row is the same change on the same commit of `main` (`8110ad0bb`), once with its own `ci.yml`
and once with the CI files of this branch. All jobs ran on `ubuntu-latest`. The warm rounds
alternated. Every run passed. `results/after.tsv` has each run: `8110ad0bb` is before and
`83ddd3cc1` is after.

| Change | Cache | Runs, before and after | Elapsed before | Elapsed after | Runner time before | Runner time after |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| One Rust line | exact | 5 and 5 | 1,027 s (878 to 1,164) | 485 s (428 to 582) | 1,919 s (1,821 to 2,061) | 1,259 s (1,203 to 1,382) |
| One Rust line | none | 1 and 1 | 959 s | 671 s | 2,239 s | 1,694 s |
| One script line | exact | 1 and 2 | 862 s | 83 s and 87 s | 1,825 s | 146 s and 157 s |

The slowest new Rust run beat the fastest old one by 296 s, so runner noise does not explain the
gain. The other rows are single runs before. The history's median for changes like the script line
is 1,025 s.

"None" is common in practice. When a pull request changes `Cargo.lock` or a `Cargo.toml`, the
restored cache only partly matches, and rust-cache then deletes compiled files older than a week.

`Test` went from 999 s to 457 s. `container smoke` stayed the same, at 381 s and 402 s, so the two
now end at about the same time.

These runs came just before the last edits to this branch, which changed comments and where
`share_test_programs.py` gets two program names.

## What limited it, and what changed

- **Pull requests that no Rust test can notice ran every Rust test.** That was 39 of 95. The old
  routing guessed from folder names. Now `.github/ci-inputs` lists what the Rust jobs and the image
  job read, and a pull request that changes none of it skips them. Those jobs delete every file
  that is not listed before they start, so a forgotten entry fails at once instead of hiding a
  later failure. `lab.py --audit` also lists every file a job opened that is not on its list. It
  found three, and none can change a result: two `.gitignore` files and a link in `.claude`.
- **`Test` spent about 300 s on linking and compiling.** Each test file was its own program, and
  five commands compiled the same crates with different features. Now one command builds
  everything, without debug information, and files that can share a process share one program per
  crate. `share_test_programs.py` does that in the CI checkout only. Files that change process-wide
  state stay separate.
- **`Test` ran one program at a time on a four-core runner.** `side_by_side.py` runs four, each
  still in its own process with cargo's arguments and environment. Programs that change the
  server's roles or `template1` take turns. Six at a time was not faster, because the processor is
  busy by then: the test phase took 95% of its runner's build time with four, and 100 to 104% with
  six.
- **Postgres compiled every catalog query before running it.** With `jit` off, `database_roles`
  went from 43 s to 15 s on its own in a local container.
- **One test needs the server to itself for 50 s.** It mostly waits, so it now runs while the other
  tests compile.
- **`Lint` and `Build and Typecheck` prepared the same runner twice.** They are one job now, and
  the build runs beside the lints. `cargo check` is gone because clippy reports the same errors
  with the same flags.

## A real bug this found

The old routing skipped every Rust test when a pull request only changed files under `docs/`. Eight
of those pages are read by Rust tests, so such a pull request could merge green and break `main`.
`docs_gap.sh` shows it: `docs/metrics.md` gives `test=false` before and `test=true` after.
`scripts/ci/test_ci_inputs.py` keeps it fixed.

On GitHub, the same commit that deletes one counter's row from `docs/metrics.md` got a green `Check`
from the old workflow, with `Test` skipped (run 51223843845). The new one ran `Test`, which failed
with "exposition counter two_bot_gateway_reconnects_total has no row in docs/metrics.md" (run
51223890795).

## Same tests, same failures

`same_tests.py 51216426905 51215368607` compares every test that an old and a new `Test` job ran.
Both ran the same 5,067 passing tests and 593 ignored ones. No name or result differs.

`known-failures.json` lists 18 failures that the old workflow caught on real pull requests: 11 in
`Test`, 3 in clippy and 4 in `Lint` and the script tests. `replay.py` runs the new job on each of
those commits and requires the original error text in its log. It found **18 of 18**
(`results/replay.txt`).

Two things differ from a normal run, because the commits are older than some checks. Every step
runs even after one failed, and the checkout is not narrowed to today's input lists.

## Why not 100 times

100 times faster than the median of 1,066 s is 11 s. `Changes` and `Check` alone take about 18 s:
8 s of work and two waits of about 5 s for a runner. A job with a container needs another 20 to
37 s before its first step.

For a Rust change, the limit is processor time on four cores. The optimized build of the shipped
program runs for about 370 s, and the last 240 s are the bot crate and one whole-program link step.
Compiling the tests takes 141 to 202 s, and running them takes about as long.

**Merging still waits for CodeQL.** `main` also requires its result, and its Rust scan took a median
of 886 s (613 to 1,108, 69 runs). It runs on every pull request, including ones that change no Rust.
It is a repository setting, not a file, so this change leaves it alone.

## Tried and left out

- Caching the workspace's own compiled crates. 67 of 83 Rust pull requests changed the core crate,
  a lock file or SQL, which rebuilds nearly everything anyway.
- Moving the test files into shared programs in the repository. `cargo test --test <file>` would
  stop working, and open pull requests edit those lists.
- A dependency layer in the `Dockerfile`, worth 70 to 87 s of `container smoke`. #3502 changes that
  file, so this waits for it.
- Faster SQL in `database_roles` waits for #3451, and so does one test that sleeps 30 s for a
  connection that never comes.

## Repeat it

```sh
cd tests/experiment-3468
python3 history.py collect --limit 150 --out runs.json   # the starting numbers
python3 history.py paths runs.json
python3 history.py summary runs.json
python3 history.py kinds runs.json

# In a separate clone. Pushes the lab branch, which starts one run.
lab-push.sh 8110ad0bb bot                 # before
lab-push.sh <commit of this branch> bot   # after; also: script, page, and --cold <new name>
python3 history.py collect --run <id> --run <id> --out after.json
python3 history.py table after.json --also failure

# Commit the workflow to a branch named experiment/ci-time-3468-replay and push it.
python3 replay.py workflow <commit of this branch> .github/workflows/replay.yml
python3 replay.py check <run id>
python3 same_tests.py <old run id> <new run id>
bash docs_gap.sh                          # from the repository root
```

A new branch has no exact cache for these jobs until `main` has run once. `lab.py jobs --save-cache`
stores one for the lab branch.

`ci-security-docs.patch` updates three sentences in `docs/ci-security.md`. #3502 changes that page, so
the patch waits for it and applies on top of it.
