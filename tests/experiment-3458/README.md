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
| #3495 functions nothing calls | 466 | No code names them, not even in a test. One design note and comments in two test files do. |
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

Both versions ran again from scratch: all tests of core, store, cutover, the bot,
Discord and the music worker, with the same script, images, random seed and an
empty database server. Every version ran twice. Test programs run one after
another, one test at a time.
[reconstruct.sh](reconstruct.sh) builds both versions from public commits:
`8110ad0bb`, and `8110ad0bb` plus the measured commits of the four pull requests,
without the changes of #3482. #3495 and #3496 each got one more commit later. Those
two commits change only documents and are not part of the measured version:

| Pull request | Measured | Later commit | Changes only |
| --- | --- | --- | --- |
| #3495 | `4130f37a8` | `7988a804d` | `docs/music-voice-node-spike.md` |
| #3496 | `645865b43` | `9f8b69d1b` | `docs/backup.md`, `docs/membership-contract.md` |

**Every remaining test gives the same result. Three surviving lines lost their only
test.**

### Tests

| Scope | Run | Outcome | Before | Removed | Added | After |
| --- | --- | --- | ---: | ---: | ---: | ---: |
| Core, store, cutover | Default | passed | 2,358 | 25 | 2 | 2,335 |
| | Default | failed | 3 | 0 | 0 | 3 |
| | Default | ignored | 222 | 10 | 1 | 213 |
| | Opt-in | passed | 216 | 10 | 1 | 207 |
| | Opt-in | failed | 16 | 0 | 0 | 16 |
| Bot, Discord, music worker | Default | passed | 2,600 | 0 | 0 | 2,600 |
| | Default | ignored | 371 | 0 | 0 | 371 |
| | Opt-in | passed | 378 | 0 | 0 | 378 |
| | Opt-in | failed | 1 | 0 | 0 | 1 |
| All | | | 6,165 | 45 | 4 | 6,124 |

A result is one line per test and run. Opt-in tests need a database, and CI skips
them. They count twice: as ignored in the default run and with their real outcome
in the opt-in run. Seven test programs that refuse CI's database name run
completely in the opt-in run, with the name they accept.

- The 45 removed results are 35 deleted tests. 10 of them are opt-in tests.
- The 4 added results are 3 tests. One is opt-in. It replaces a deleted test of
  the same rule.
- Every other result is the same in all four pairs of runs, matched by run, test
  program, test name and outcome. The lists are in
  [core](evidence/core/tests-changed.tsv) and [bot](evidence/bot/tests-changed.tsv).
- The same tests fail before and after, with the same message
  ([core](evidence/core/tests-failing.tsv), [bot](evidence/bot/tests-failing.tsv)).
  See [Skipped and failing tests](#skipped-and-failing-tests).

### Coverage

| Tests that ran | Surviving lines that ran before | Lost | Gained |
| --- | ---: | ---: | ---: |
| Core, store, cutover | 84,598 | 307 | 16 |
| Bot, Discord, music worker | 189,615 | 0 | 26 |
| **All of them together** | **238,789** | **3** | **42** |

These are lines in the `src` folders, tests in the same file included. A line is
lost when it ran in either run before the cuts and in no run after them. The
counts per crate and every changed line are in
[all](evidence/all/coverage-per-crate.tsv), [core](evidence/core/coverage-per-crate.tsv)
and [bot](evidence/bot/coverage-per-crate.tsv), with a `coverage-changed.tsv`
next to each.

**The core row** loses 307 lines because #3496 deletes the opt-in tests that ran
them. 304 of them also run in the bot and Discord tests, before and after.

**The three lost lines** are the body of `connect_pool`, `crates/store/src/pool.rs`
104 to 106. No shipped program calls it, before or after. Its only caller was the
setup of `membership_pg.rs`, one of the test files that #3496 deletes. The function
it wraps, and the check of the database security setting, still run in tests. #3496
can delete `connect_pool` too. That would be a new cut, so it is not in these numbers.

An earlier version of this report said that no line was lost. It counted the
default tests only.

### Bot, Discord and music

The cuts delete 31 lines there, 20 of them production lines, and change one
comment. All of it comes from #3495.

| Deleted function | Lines | Production lines | Ran before | Named anywhere else |
| --- | ---: | ---: | --- | --- |
| `run_limit`, `crates/bot/src/voice_rooms_limit.rs` | 16 | 11 | never | no |
| `expect_join`, `crates/discord/src/pipeline.rs` | 9 | 6 | never | no |
| `test_resolved_bot_user_id`, `crates/discord/src/interactions.rs` | 6 | 3 | never | no |
| `player_path`, `crates/core/src/music_voice.rs` | 7 | 5 | never | in one design note |

The other lines are comments and blank lines. The last function is in core and not
part of the 31 lines. Only the bot's music code uses that file.

[scope.py](scope.py) lists what each crate depends on: other crates, files outside
its folder, and dependency versions ([scope.tsv](evidence/scope.tsv)).

- The music worker's own files did not change. It depends on core but uses only
  `Secret` from it, and that file did not change. Its tests ran anyway.
- `music-core`, `music-nntune`, `music-worker-dave`, `two-bot-music-audio`,
  `two-bot-voice-probe`, `two-bot-sqlx` and `two-bot-testsupport` have no changed
  file, no changed dependency and no changed outside file. The table above has
  the lines of them that the tests ran. Their own tests did not run here.

**Some lines vary from run to run in this scope.** Two runs of the same version
differ in 23 lines before the cuts and in 28 after them. They depend on timing:
a loop that waits, a `select!` where two events race, a heartbeat that comes in
time or not. So a single pair of runs shows 1 to 4 lost lines, but each of those
also ran after the cuts, in the other run.

No test changed here, so the 26 gained lines should be timing too. 9 of them also
ran in four earlier runs of the original version. Four others looked systematic,
because they ran in both runs after the cuts and never before:

- `crates/core/src/game_activity.rs` 655 to 657. One test stamps the end of a voice
  span and the start of the next with the real clock. In the same millisecond the
  spans touch, and later they leave a gap, which these lines handle. 400 repeats
  of that test took the gap path 54 times before the cuts and 92 times after, on a
  busier server ([counts](evidence/bot/voice-span-repeats.tsv)).
- `crates/music-worker/src/cadence.rs:205` runs when the audio queue runs dry. The
  server was busier during the runs after the cuts, which took 15 minutes instead
  of 11. No code that this crate uses changed.

### Skipped and failing tests

| Tests | Before | After | Why |
| --- | ---: | ---: | --- |
| Opt-in backfill tests of the store | 15 | 15 | They already fail on `main`. #1519 set them aside. |
| `parity_mismatch_cursor_and_read_only_acceptance` | 1 | 1 | Opt-in and outdated: it expects input that the code now refuses on purpose. |
| `cli_write_failure_and_crash_never_publish...` | 1 | 1 | It needs the bot program, which the core scope does not build. |
| `seeded_aggregates_render_exactly...`, `absent_servers_are_found...` | 2 | 2 | They refuse CI's database name outside GitHub. Both pass in the opt-in run, which gives them the name they accept. |
| `cold_voice_resume_commits_replay_before_identify...` of the bot | 1 | 1 | Opt-in. It times out after 20 seconds in the original version too. |
| `regenerate_reference_docs` | skipped | skipped | It is a tool that rewrites the committed docs. |

20 tests of the core scope count as passed but skip themselves, the same 20 before
and after ([list](evidence/core/tests-self-skipped.tsv)). 19 test `cutover`
commands and refuse CI's database name. One needs the bot program. In the bot
scope no test skips itself.

### Earlier runs

The numbers of the previous replay still hold for what it measured: the default
tests of core, store and cutover. 74,793 surviving lines, 0 lost, 24 gained, in
all four pairs ([coverage-changed.tsv](evidence/coverage-changed.tsv),
[tests-totals.txt](evidence/tests-totals.txt),
[tests-changed.tsv](evidence/tests-changed.tsv),
[tests-failing-in-both.tsv](evidence/tests-failing-in-both.tsv)). Its tests ran at
low priority on a busy server, and two of them timed out in both versions. They
pass now.

An older replay ran four groups of test programs side by side. Its repeat lost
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
side-by-side range depends on timing. The cuts do not change `router.rs`. The new
runs logged the same 84 lines and gave the same counts for all 128 seeds below.

**Ten lines in `voice_naming.rs`.** One test draws random templates. For each of
128 fixed seeds it runs these lines equally often before and after
([naming-seeds.tsv](evidence/controlled/naming-seeds.tsv)). 37 to 62 of the 128
seeds reach a given line and 34 reach none of the ten, so a run that misses
all ten is ordinary.

### What this does not cover

- The release programs were not compared byte for byte.
- The four cuts were tested together. CI tests each one alone, without the opt-in
  tests and without coverage.
- Both versions start from `8110ad0bb`. `main` and #3482 have moved on since.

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
Run it from the repository root. Each `coverage.sh` takes 5 to 15 minutes and
builds with 10 jobs. All share one build folder of up to 5 GB.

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

# Tests and coverage of both versions, and the two controlled experiments
for version in base head; do
  $proof/coverage.sh versions/$version results/core/$version build core
  $proof/coverage.sh versions/$version results/bot/$version build bot
done

# Every pair of runs, per scope. Then all tests together
for scope in core bot; do
  $proof/compare_runs.sh versions/head results/$scope/base results/$scope/head evidence/$scope
done
$proof/compare_coverage.py versions/head HEAD~1 HEAD \
  "$(ls results/*/base/run-*/lines.lcov | paste -sd,)" \
  "$(ls results/*/head/run-*/lines.lcov | paste -sd,)"
diff -r results/core/base/controlled results/core/head/controlled   # side by side may vary

# What each crate depends on, and which of that changed
$proof/scope.py versions/head HEAD~1 HEAD
```

`dead_code.py` joins every library, program and example into one throwaway
crate, because the compiler treats a `pub` item in a library as used. It plants
one unused function and fails if the compiler does not report it.
