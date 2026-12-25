# Faster CI for pull requests (#3468)

**Verdict: a smaller proven gain. 100 times faster is not possible here.** A pull request that no
Rust test can notice finishes in 85 s instead of 862 s, 10 times faster. A Rust change finishes in
485 s instead of 1,027 s, 2.1 times faster, and uses a third less runner time. Every check stays
required, and all 18 known failures are still caught. The first version of this branch lost some
coverage. A review found that, and it is fixed below.

## Before

`results/before.tsv` has every successful first attempt among the newest 150 runs of `ci.yml` on
22 December 2026. Elapsed is from the run's creation to the end of its last job. Runner time is
the sum of its jobs.

| Pull requests | Runs | Elapsed, median (range) | Runner time, median (range) |
| --- | ---: | ---: | ---: |
| Can change the image | 53 | 1,094 s (805 to 1,282) | 2,047 s (1,725 to 2,561) |
| Can change a Rust job, not the image | 5 | 1,040 s (813 to 1,127) | 2,006 s (1,760 to 2,009) |
| Neither | 37 | 1,022 s (436 to 1,239) | 1,934 s (799 to 2,242) |

`Test` decided the elapsed time. Its median was 1,040 s, against 410 s for `container smoke`,
256 s for `Lint` and 214 s for `Build and Typecheck`.

## After

Each row is the same change on the same commit of `main` (`8110ad0bb`), once with its own `ci.yml`
and once with the CI files of this branch. All jobs ran on `ubuntu-latest`. The warm rounds
alternated. Every run passed. `results/after.tsv` has each run: `8110ad0bb` is before,
`83ddd3cc1` is after, and `ee12ebad2` is after the fix below.

| Change | Cache | Runs, before and after | Elapsed before | Elapsed after | Runner time before | Runner time after |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| One Rust line | exact | 5 and 5 | 1,027 s (878 to 1,164) | 485 s (428 to 582) | 1,919 s (1,821 to 2,061) | 1,259 s (1,203 to 1,382) |
| One Rust line | none | 1 and 1 | 959 s | 671 s | 2,239 s | 1,694 s |
| One script line | exact | 1 and 2 | 862 s | 83 s and 87 s | 1,825 s | 146 s and 157 s |

The slowest new Rust run beat the fastest old one by 296 s, so runner noise does not explain the
gain. The other rows are single runs before. The history's median for changes like the script line
is 1,022 s.

"None" is common in practice. When a pull request changes `Cargo.lock` or a `Cargo.toml`, the
restored cache only partly matches, and rust-cache then deletes compiled files older than a week.

`Test` went from 999 s to 457 s. `container smoke` stayed the same, at 381 s and 402 s, so the two
now end at about the same time.

These runs came before the fix below, which changes what is skipped and not how a job runs. With the
fix, one script line on the base of this branch took 85 s and 146 s of runner time. A push without
an exact cache took 636 s.

## What limited it, and what changed

- **Pull requests that no Rust test can notice ran every Rust test.** That was 37 of 95. The old
  routing guessed from folder names. Now `.github/ci-inputs` lists what the Rust jobs and the image
  job do not read, and a pull request that changes only those files skips them. Any other file,
  including one that no list names, runs the job. On a pull request the jobs delete the listed files
  before they start, so a test that starts to read one fails at once. A push to `main` runs every
  job with the whole checkout. `lab.py jobs --audit` lists every file a job opened that a pull request
  deletes. It found one, a link in `.claude`, which cannot change a result.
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

The old routing skipped every Rust test when a pull request only changed files under `docs/`. Nine
of those pages are read by Rust tests, so such a pull request could merge green and break `main`.
`docs_gap.sh` shows it: `docs/metrics.md` gives `test=false` before and `test=true` after.
`scripts/ci/test_ci_inputs.py` keeps it fixed.

On GitHub, the same commit that deletes one counter's row from `docs/metrics.md` got a green `Check`
from the old workflow, with `Test` skipped (run 51223843845). The new one ran `Test`, which failed
with "exposition counter two_bot_gateway_reconnects_total has no row in docs/metrics.md" (run
51223890795). It still does with the fix below (run 51234151370).

## Coverage the first version lost, and the fix

The first version (`672b3d3ab`) listed what the jobs read, and deleted everything else even on a push.
But Cargo and its tools also find files by their place, without a name anywhere: `tests/*.rs`,
`tests/*/main.rs`, `examples/`, `benches/`, `build.rs`, `src/bin/`, `.cargo/config.toml`,
`rust-toolchain`, `.rustfmt.toml` and `.clippy.toml`. A new one was on no list, so nothing ran it and
nothing said so. `Test` runs the root tests. Clippy builds those, the programs, the examples, the
benchmarks and the build script. The Cargo and toolchain settings change the image build too.

Turning the lists around fixes selection and deletion together, because both use the same list. Each
run below adds only the named files to the commit before it. `probe.sh` writes them.

| Added | Counts as | Before the fix | With the fix (`ee12ebad2`) |
| --- | --- | --- | --- |
| failing `tests/root_probe.rs` | pull request | `Test` skipped, `Check` green (51230985046) | `Test` and `Check` fail (51232167012) |
| failing `tests/root_probe.rs` | push | file deleted, `Test` green (51231038152) | `Test` and `Check` fail (51232220134) |
| failing `tests/probe/main.rs` with a module and a data file | pull request | not run | `Test` and `Check` fail (51232433506) |
| only a wrong value in that data file | pull request | not run | `Test` and `Check` fail (51234127997) |
| both layouts, passing | pull request | not run | both ran, `Check` green (51232196244) |

The first two failing runs with the fix end with `FAILED 0095-root_probe-2ab60e07d7fb03a5 (101, 0.0s)`,
`tests/root_probe.rs:3:5` and
`97 programs passed, 1 failed`. The control ends with `99 programs passed, 0 failed`.

`scripts/ci/test_ci_inputs.py` has one table of paths for selection and deletion, with both layouts and
every file named above. 17 of its cases fail on `672b3d3ab`. It also requires that a push runs every
job and deletes nothing.

## Same tests, same failures

`same_tests.py` compares every result of an old and a new `Test` job by name, with the five
documentation tests. On `8110ad0bb`, both ran the same 5,067 passing tests and 593 ignored ones (runs
51216426905 and 51215368607). On the base of this branch, the old workflow passed 5,059 and ignored
584 (run 51211640386). The control above gave the same results plus its two new tests, and nothing
else.

`known-failures.json` lists 18 failures that the old workflow caught on real pull requests: 11 in
`Test`, 3 in clippy and 4 in `Lint` and the script tests. `replay.py` runs the new job on each of
those commits and requires the original error text in its log. It found **18 of 18**
(`results/replay.txt`).

Two things differ from a normal run, because the commits are older than some checks. Every step
runs even after one failed, and no file is deleted. So `replay.py routes` checks the other half: with
the lists of this branch, the pull request of each failure still runs the job that caught it.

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

Start in the root of a checkout that has these tools. `paths` and `routes` fetch old commits from
`origin`, so it cannot be a shallow clone.

Both list the files of the merge commit that a run tested, which the run's log names. GitHub deletes
logs, by default after 90 days. Then the list is an estimate: the changes since the commit left the
current base of its pull request. GitHub names no pull request for a commit that a later push replaced,
so for those the estimate uses `main`. That is only right because every pull request here was based on
`main`. The output says which lists are estimates, and which runs have none.

```sh
tools=$PWD/tests/experiment-3468
python3 "$tools/history.py" collect --limit 150 --out runs.json   # the starting numbers
python3 "$tools/history.py" paths runs.json
python3 "$tools/history.py" summary runs.json
python3 "$tools/history.py" kinds runs.json
```

**`lab-push.sh` force-pushes `experiment/ci-time-3468-lab` on `origin` and overwrites what is there.**
Each push starts one run. It also resets the checkout it runs in, so run it in a separate clone. Keep
using the tools of the first checkout, because `8110ad0bb` is older than they are and the clone
loses its own.

```sh
git clone "$(git remote get-url origin)" ../ci-time-3468-lab
cd ../ci-time-3468-lab
"$tools/lab-push.sh" 8110ad0bb bot                 # before
"$tools/lab-push.sh" <commit of this branch> bot   # after; also: script, page, and --cold <new name>
"$tools/lab-push.sh" <commit of this branch> probe-file-fail --as push   # also: folder, data, both; pass
cd -
python3 "$tools/history.py" collect --run <id> --run <id> --out after.json
python3 "$tools/history.py" table after.json --also failure
```

A new branch has no exact cache for these jobs until `main` has run once. In the root of that clone,
`python3 "$tools/lab.py" jobs --save-cache` writes a workflow that stores one. Commit it to the lab
branch and push it.

Back in the first checkout:

```sh
python3 "$tools/replay.py" workflow <commit of this branch> .github/workflows/replay.yml
# Commit that file to a branch named experiment/ci-time-3468-replay and push it.
python3 "$tools/replay.py" check <run id>
python3 "$tools/replay.py" routes
python3 "$tools/same_tests.py" <old run id> <new run id>
bash "$tools/docs_gap.sh"
```

`ci-security-docs.patch` updates three sentences in `docs/ci-security.md`. #3502 changes that page, so
the patch waits for it and applies on top of it.
