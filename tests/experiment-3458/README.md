# Can half of the TWO Bot code go? (#3458)

**No, not by deleting code that does nothing.** Every line that no shipped
program can reach, plus every exact copy, is at most 11.3% of the handwritten
production Rust. The rest of a half would be about 76,000 lines of code that
runs. Those can only go by removing features or rewriting working code.

**Smaller proven gain:** four pull requests delete 2,922 production lines
(1.5%) that nothing runs, and 2,278 lines of tests.

| Handwritten Rust at `8110ad0bb` | Before | After | Change |
| --- | ---: | ---: | ---: |
| Production lines | 196,497 | 193,575 | -2,922 (1.5%) |
| Production tokens | 1,356,607 | 1,335,625 | -20,982 (1.5%) |
| Test lines | 332,306 | 330,028 | -2,278 (0.7%) |
| Generated lines | 166 | 166 | 0 |

Tokens are there because joining or moving lines changes the line count and
leaves the token count alone. A line counts when it holds code: blank lines,
comments and doc comments do not. Counts per crate are in
[count-before.tsv](evidence/count-before.tsv) and
[count-after.tsv](evidence/count-after.tsv).

## What each pull request deletes

| Pull request | Production lines | Why nothing breaks |
| --- | ---: | --- |
| #3493 staging read encoders | 801 | No program or script calls them. |
| #3494 command restoration rehearsal | 908 | It ran the original cutover against a pretend Discord. Only its own tests called it. |
| #3495 functions nothing calls | 466 | Nothing in the repository names them, not even a test. |
| #3496 second writer of member events | 747 | The bot writes these tables through `crates/cutover`. Only tests called this one. |

## Why half is out of reach

| Limit on what can go without losing a feature | Lines | Share |
| --- | ---: | ---: |
| Code no shipped program, example or script can reach | 16,779 | 8.5% |
| Exact repeats of at least 50 tokens | about 5,300 | 2.7% |
| Together, at most | about 22,100 | 11.3% |
| Needed for half | 98,249 | 50% |

The repeats are measured in tokens (36,912) and shown here as lines at the
average line length. Another 12% of tokens have the same shape with other
names. Those are lookalikes. Merging them would swap repeated code for generic
code, so they are not counted as removable.

## Same behavior and coverage

The tests of `core`, `store` and `cutover` ran before and after all four cuts
together, with the store's opt-in database tests, on CI's pinned images.

- **Tests:** 2,628 results before and 2,587 after. 35 tests are gone and 3 are
  new, one of them a renamed test ([tests-changed.tsv](evidence/tests-changed.tsv)).
  Every other test gives the same result. The same 20 fail before and after
  ([list](evidence/tests-failing-before-and-after.txt)): 15 opt-in backfill
  tests that already fail on `main`, and 5 that need something this setup lacks.
- **Coverage:** 74,809 surviving lines ran before. All but 12 ran after
  ([coverage-differences.tsv](evidence/coverage-differences.tsv)), and no
  deleted test reaches those 12:
  - 10 are in `voice_naming.rs`, hit 2 to 12 times per run by random
    templates. Two runs of the same old commit also differ from each other there.
  - 2 are in `router.rs` and only format a log message. The permission check
    around them ran 7,985 times and refused 3,058 times in all three runs. The
    likely reason, not reproduced, is timing: the arguments are only formatted
    while another test in the same process is listening to the log.

Not measured: the release programs were not compared byte for byte. The "after"
run used the four cuts before their last fixes, which changed three comments and
`fuzz/Cargo.lock`. CI builds and tests each pull request in its final form.

## Left for later

13,925 unreachable lines remain. [later.tsv](evidence/later.tsv) lists every
file with the lines it would save and what it waits for.

| Waits for | Lines |
| --- | ---: |
| A review per function: only tests call it, 130 files | 5,077 |
| A decision: planned features not connected yet | 3,353 |
| Open pull requests #3423, #3451, #3479, #3482, #3486, #3489, #3492 or #3500 | 1,860 |
| Nothing. It is test data in production files, and moving it earns no credit | 1,635 |
| A decision: checks that the docs describe and no program runs | 971 |
| Experiments still running, #3463 among them | 547 |
| The staging slash command smoke test, which uses it | 482 |

The planned features are the voice template assistant (1,239), event attendance
for #2614 (975), event voice channels (732), warning history (209) and live
website transport (198). Each needs an owner to say finish it or delete it.
Deleting it here would remove a feature someone still expects.

## Repeat it

Needs the pinned Rust toolchain, Docker, and the `llvm-tools` component. `BASE`
is a clone at `8110ad0bb`. `HEAD` is the same clone with the changes of the four
pull requests, without the changes of #3482, which two of them build on.

```sh
cargo build --release --manifest-path tests/experiment-3458/Cargo.toml
tool=tests/experiment-3458/target/release/experiment-3458
$tool count BASE                                    # before
$tool count HEAD                                    # after
$tool copies BASE                                   # repeated code
python3 tests/experiment-3458/dead_code.py BASE WORK --out dead.json
$tool weigh BASE dead.json                          # unreachable lines per file

tests/experiment-3458/coverage.sh BASE cov-base BUILD LLVM_BIN two-bot-core two-bot-store two-bot-cutover
tests/experiment-3458/coverage.sh HEAD cov-head BUILD LLVM_BIN two-bot-core two-bot-store two-bot-cutover
python3 tests/experiment-3458/compare_coverage.py HEAD 8110ad0bb HEAD_COMMIT cov-base/lines.lcov cov-head/lines.lcov
```

`dead_code.py` joins every library, program and example into one throwaway
crate, because the compiler treats a `pub` item in a library as used. It plants
one unused function and fails if the compiler does not report it.
