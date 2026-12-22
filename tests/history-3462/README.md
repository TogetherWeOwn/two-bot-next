# Would today's tests catch the bugs we already fixed?

This folder measures that for issue #3462. It puts one old bug back into main, runs today's tests and
records whether any of them fail. It also holds new tests for ten bugs that today's tests miss.

Everything here is synthetic.

## Result

Main is `8110ad0bb`. It has 786 commits of type `fix`.

| Fixes | Count |
| --- | ---: |
| Left out: security or access (104), no bot or Worker code (214), tests, docs or CI (92), no production line changed (7) | 417 |
| Unknown: later code changes stop the old bug from being put back | 308 |
| Put back and tested | 61 |

The 61 are the ones whose code has changed least. They do not stand for the other 308.

| What today's tests do with the old bug | Count |
| --- | ---: |
| A test fails | 30 |
| The tests no longer compile, so CI would fail | 9 |
| Only tests marked `#[ignore]` fail, and no workflow runs those | 4 |
| Nothing fails | 11 |
| Unknown: the bot no longer compiles with the old bug | 6 |
| Not a bug: the fix only tidied code, so it serves as the control | 1 |

That leaves 54 old bugs that can be tested.

| | Before | With the new tests | Change |
| --- | ---: | ---: | ---: |
| Old bugs noticed | 39 of 54 (72%) | 49 of 54 (91%) | +10 (+18.5 points) |
| Old bugs that make a test fail | 30 of 54 (56%) | 40 of 54 (74%) | +10 (+18.5 points) |

CI does not run the new tests, so CI alone still notices only 39.

[baseline.tsv](evidence/baseline.tsv) has one row per fix. [inventory.tsv](evidence/inventory.tsv) has all
786 with the reason for each. [replay.tsv](evidence/replay.tsv) has each result of the new tests.

## Run it

Use a disposable Linux machine with Docker, Rust, Node 22, Python and `psql`. The scripts change files in the
checkout they run from.

```sh
cd tests/history-3462
python3 inventory.py > evidence/inventory.tsv   # rebuild the list from git history
./baseline.sh e3a30b7d1 /tmp/out                # does today's suite notice this old bug?
./baseline.sh clean /tmp/clean                  # the same run without a bug
```

`baseline.sh` leaves its database running. The new tests use it too.

```sh
export GITHUB_ACTIONS=true TWO_DATABASE_TLS=local-only
export TWO_TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/two_bot_test_ci
export TWO_GATEWAY_TEST_DATABASE_URL=postgresql://agent_test@localhost:5432/agent_test
python3 replay.py --work /tmp/work > evidence/replay.tsv
```

`cases/` uses public functions. `inside/` needs private ones, so `replay.py` adds one `mod` line to its own
copy of the bot. To remove all of this, delete the folder.

## Limits

- One verdict covers a whole fix. A fix that repaired two things counts as caught when a test notices one.
- A fix is in the list only when its commit subject starts with `fix`.
- The security filter reads commit subjects. It may leave out a few fixes that were not about security.
- `ac9dbc49b` changed only the address of an image. A test for it would repeat the address, so it has none.
- `18bde75ab` has no result on its real old revision, which lacks a library the test needs.
- `a1fbf50db` changed only how paused test clocks behave. Members never saw it.
