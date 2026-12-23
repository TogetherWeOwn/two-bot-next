# Can half of the TWO Bot code go? (#3458)

**Missed.** Four pull requests delete 2,922 production lines that nothing
runs. That is 1.5%, not 50%.

Deleting everything that no shipped program can reach, plus every later copy of
the same 50 tokens, touches 10.9% of the lines. That limit holds for these two
methods only. It does not prove that half is impossible, because
rewriting code that runs was not tried.

| Handwritten Rust at `8110ad0bb` | Before | After | Change |
| --- | ---: | ---: | ---: |
| Production lines | 196,389 | 193,467 | -2,922 (1.5%) |
| Production tokens | 1,355,718 | 1,334,736 | -20,982 (1.5%) |
| Test lines | 332,414 | 330,136 | -2,278 (0.7%) |
| Generated lines | 166 | 166 | 0 |

Tokens are there because joining or moving lines changes the line count and
leaves the token count alone. A line counts when it holds code: blank lines,
comments and doc comments do not. Code marked as test-only counts as test code,
also when it is one value or branch inside a shipped function. The first version
of this report missed those, 108 lines in both columns. Counts per crate are in
[count-before.tsv](evidence/count-before.tsv) and
[count-after.tsv](evidence/count-after.tsv).

## What each pull request deletes

| Pull request | Production lines | Why nothing breaks |
| --- | ---: | --- |
| #3493 staging read encoders | 801 | No program or script calls them. |
| #3494 command restoration rehearsal | 908 | It ran the original cutover against a pretend Discord. Only its own tests called it. |
| #3495 functions nothing calls | 466 | Nothing in the repository names them, not even a test. |
| #3496 second writer of member events | 747 | The bot writes these tables through `crates/cutover`. Only tests called this one. |

## How far these two methods reach

| Handwritten production lines at `8110ad0bb`, all counted | Lines | Share |
| --- | ---: | ---: |
| No shipped program, example or script can reach them | 16,779 | 8.5% |
| They hold part of a later copy of at least 50 identical tokens | 5,113 | 2.6% |
| Either of the two | 21,463 | 10.9% |
| Half | 98,195 | 50% |

The first version of this report said "about 5,300" lines of copies and 11.3%
together. That was an estimate: 36,912 copied tokens divided by the average of
6.9 tokens per line. The numbers above count the lines themselves. 4,438 of the
5,113 lines hold nothing but copied tokens.

What the numbers do not say:

- Deleting a copy needs a call in its place, so the real saving is smaller.
- A looser idea of "copy" covers more. Runs of 25 tokens with the same shape,
  whatever the names, touch 101,668 lines. Merging those means rewriting working
  code into shared code. How much that would save was not measured.
- "Can reach" is what the compiler can prove. Code that could run but never does
  is not in the first row.

[copies.tsv](evidence/copies.tsv) has all four counts.

## Same behavior and coverage

Both versions ran again from scratch, with the same script, images, random seed
and an empty database server. The test programs run one after another, one test at
a time.
[reconstruct.sh](reconstruct.sh) builds them from public commits: `8110ad0bb`,
and `8110ad0bb` plus the final commits of the four pull requests, without the
changes of #3482. The first version of this report tested an earlier commit.

### Tests

2,628 results before, 2,587 after
([tests-totals.txt](evidence/tests-totals.txt)). A result is one line per test
and run. The store's opt-in tests count twice, as ignored in the default run and
with their real outcome in the opt-in run.

| Run | Outcome | Before | Removed | Added | After |
| --- | --- | ---: | ---: | ---: | ---: |
| Default | passed | 2,356 | 25 | 2 | 2,333 |
| Default | failed | 5 | 0 | 0 | 5 |
| Default | ignored | 222 | 10 | 1 | 213 |
| Opt-in | passed | 30 | 10 | 1 | 21 |
| Opt-in | failed | 15 | 0 | 0 | 15 |
| All | | 2,628 | 45 | 4 | 2,587 |

- The 45 removed results are 35 deleted tests. 10 of them are opt-in tests, so
  they count twice.
- The 4 added results are 3 tests. One is opt-in. It replaces a deleted test of
  the same rule.
- [tests-changed.tsv](evidence/tests-changed.tsv) names all of them. Every other
  result is the same, matched by run, test program, test name and outcome.
- The same 20 tests fail before and after, each with the same message
  ([list](evidence/tests-failing-in-both.tsv)). 5 refuse this setup or time out
  in it. The other 15 are opt-in backfill tests that already fail on `main`.

### Coverage

| Compared | Surviving lines that ran before | Lost | Gained |
| --- | ---: | ---: | ---: |
| Before and before again | 76,737 | 0 | 0 |
| After and after again | 74,837 | 0 | 0 |
| **Before and after**, all four pairs of runs | **74,793** | **0** | **24** |

These are lines in the `src` folders, tests in the same file included. The new
tests run the 24 gained lines
([coverage-changed.tsv](evidence/coverage-changed.tsv)).

An earlier replay ran four groups of test programs side by side. Its repeat lost
one line, `crates/testsupport/src/lib.rs:370`. That line runs only when two
programs build the same database template at once. It ran 0 to 3 times per run,
over four runs of each version
([programs-side-by-side.tsv](evidence/controlled/programs-side-by-side.tsv)).
Running the programs one after another removes that race.

### Why the first comparison lost 12 lines

It ran tests side by side with random seeds. Two things then changed from run to
run, in either version
([old-runs.tsv](evidence/controlled/old-runs.tsv)). [controlled.sh](controlled.sh)
repeats both.

**Two lines that format a log message, `router.rs:804` and `806`.** They only run
while something in the same process listens to the log. The first report blamed
the wrong test for that. The listener is in `database_url_acceptance`, and the
test beside it refuses 2,400 commands. In both old runs before the cuts those two
finished within five tests of each other. In the old run after the cuts, the
refusing test finished ten tests before the listener test.

| Schedule | Refusals | Line 804, before | Line 804, after |
| --- | ---: | ---: | ---: |
| A listener is on during every refusal | 84 | 84 | 84 |
| Listener test first, then the refusals | 2,400 | 0 | 0 |
| Refusals first, then the listener test | 2,400 | 0 | 0 |
| Side by side, 40 runs | 2,400 | 2,327 to 2,396 | 2,382 to 2,393 |

In the first row the bot logs the same 84 lines before and after
([permission-log.txt](evidence/controlled/permission-log.txt), made-up ids). The
side-by-side range depends on timing. The cuts do not change `router.rs`.

**Ten lines in `voice_naming.rs`.** One test draws random templates. For each of
128 fixed seeds it runs these lines equally often before and after
([naming-seeds.tsv](evidence/controlled/naming-seeds.tsv)). 37 to 62 of the 128
seeds reach a given line and 34 reach none of the ten, so a run that misses
all ten is ordinary.

### What this does not cover

- The tests of `bot`, `discord` and the music crates did not run here. The cuts
  change 4 files there: 31 lines go and one comment changes. CI runs those tests
  on each pull request.
- The release programs were not compared byte for byte.
- The four cuts were tested together. CI tests each one alone.

## Left for later

13,925 unreachable lines remain. [later.tsv](evidence/later.tsv) lists every
file with the lines it would save and what it waits for.

| Waits for | Lines |
| --- | ---: |
| A review per function: only tests call it, 130 files | 5,077 |
| A decision: planned features not connected yet | 3,353 |
| Open pull requests #3423, #3451, #3479, #3482, #3486, #3489, #3492, #3500, #3501 or #3509 | 1,888 |
| Nothing. It is test data in production files, and moving it earns no credit | 1,635 |
| A decision: checks that the docs describe and no program runs | 971 |
| Experiments still running, #3463 among them | 519 |
| The staging slash command smoke test, which uses it | 482 |

The planned features are the voice template assistant (1,239), event attendance
for #2614 (975), event voice channels (732), warning history (209) and live
website transport (198). Each needs an owner to say finish it or delete it.
Deleting it here would remove a feature someone still expects.

## Repeat it

Needs git, Docker, Python 3 and the Rust toolchain in `rust-toolchain.toml`.
Run it from the repository root. Each `coverage.sh` takes about ten minutes. Both
share one build folder of about 5 GB.

```sh
proof=tests/experiment-3458

# Both versions, from public commits. Stops if the result is not the tree
# this report measured.
$proof/reconstruct.sh versions

# Size, unreachable code and copies
cargo build --release --manifest-path $proof/Cargo.toml
tool=$proof/target/release/experiment-3458
$tool count versions/base
$tool count versions/head
python3 $proof/dead_code.py versions/base work --out dead.json
$tool weigh versions/base dead.json
$tool copies versions/base dead.json 50
$tool copies versions/base dead.json 25

# Tests, coverage and the two controlled experiments, for both versions
$proof/coverage.sh versions/base results/base build
$proof/coverage.sh versions/head results/head build
$proof/compare_tests.py results/base/run-1 results/head/run-1
$proof/compare_coverage.py versions/head HEAD~1 HEAD results/base/run-1/lines.lcov results/head/run-1/lines.lcov
diff -r results/base/controlled results/head/controlled   # side by side may vary
```

`dead_code.py` joins every library, program and example into one throwaway
crate, because the compiler treats a `pub` item in a library as used. It plants
one unused function and fails if the compiler does not report it.
