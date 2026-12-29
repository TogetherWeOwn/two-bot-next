const assert = require("node:assert/strict");
const { execFileSync, spawn, spawnSync } = require("node:child_process");
const {
  chmodSync,
  copyFileSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  writeFileSync,
} = require("node:fs");
const { tmpdir } = require("node:os");
const { join, resolve } = require("node:path");
const { test } = require("node:test");

const ROOT = resolve(__dirname, "../..");
const SCRIPT = join(ROOT, "scripts", "lint-python.sh");
const CHECK_JSON_READS = join(ROOT, "scripts", "ci", "check_json_reads.py");
const RUFF_TOML = join(ROOT, "ruff.toml");
const SCRIPT_INTAKE = join(ROOT, "scripts", "script_intake.py");
const ROLLBACK_PROBE = join(ROOT, "scripts", "rollback_readiness_probe.py");
const ROLLBACK_PROBE_TEST = join(ROOT, "scripts", "test_rollback_readiness_probe.py");
const ROLLBACK_PROBE_LIMITS_TEST = join(
  ROOT,
  "scripts",
  "test_rollback_readiness_input_limits_acceptance.py",
);
const SAME_TESTS = join(ROOT, "tests", "experiment-3468", "same_tests.py");
const REPLAY_3468 = join(ROOT, "tests", "experiment-3468", "replay.py");
const HISTORY_3468 = join(ROOT, "tests", "experiment-3468", "history.py");
const KNOWN_FAILURES_3468 = join(ROOT, "tests", "experiment-3468", "known-failures.json");

const SYNTHETIC_PYRIGHT = JSON.stringify(
  {
    pythonVersion: "3.11",
    pythonPlatform: "Linux",
    typeCheckingMode: "basic",
    extraPaths: ["scripts", "tests/experiment-3468"],
    reportAny: "error",
    reportUnknownVariableType: "error",
    reportUnknownArgumentType: "error",
    reportUnknownMemberType: "error",
    reportUnnecessaryComparison: "error",
    reportUnreachable: "error",
    executionEnvironments: [
      {
        root: "scripts/script_intake.py",
        reportAny: "none",
        reportUnknownVariableType: "none",
        reportUnknownArgumentType: "none",
        reportUnknownMemberType: "none",
      },
    ],
  },
  null,
  2,
);

const SYNTHETIC_GH_PYRIGHT = JSON.stringify(
  {
    pythonVersion: "3.11",
    pythonPlatform: "Linux",
    typeCheckingMode: "basic",
    extraPaths: [".", "../../scripts"],
    reportAny: "error",
    reportUnknownVariableType: "error",
    reportUnknownArgumentType: "error",
    reportUnknownMemberType: "error",
    reportUnnecessaryComparison: "error",
    reportUnreachable: "error",
  },
  null,
  2,
);

function fixtureGitEnv(overrides = null) {
  const env = { ...process.env };
  delete env.GIT_INDEX_FILE;
  delete env.GIT_DIR;
  delete env.GIT_WORK_TREE;
  delete env.GIT_COMMON_DIR;
  delete env.CI;
  delete env.GITHUB_ACTIONS;
  if (overrides) {
    Object.assign(env, overrides);
  }
  return env;
}

function runLint(cwd, args = [], env = null) {
  return spawnSync("bash", ["scripts/lint-python.sh", ...args], {
    cwd,
    env: env || fixtureGitEnv(),
    encoding: "utf8",
  });
}

function git(cwd, args, env = null) {
  return execFileSync("git", args, {
    cwd,
    env: env || fixtureGitEnv(),
    encoding: "utf8",
  }).trim();
}

function gitCommit(cwd, message, env = null, extraArgs = []) {
  return spawnSync("git", ["commit", "-m", message, ...extraArgs], {
    cwd,
    env: env || fixtureGitEnv(),
    encoding: "utf8",
  });
}

function spawnCollect(command, args, { cwd, env = null, detached = true }) {
  const child = spawn(command, args, {
    cwd,
    env: env || fixtureGitEnv(),
    detached,
    stdio: ["ignore", "pipe", "pipe"],
  });
  let stdout = "";
  let stderr = "";
  let closed = false;
  child.stdout.setEncoding("utf8");
  child.stderr.setEncoding("utf8");
  child.stdout.on("data", (chunk) => {
    stdout += chunk;
  });
  child.stderr.on("data", (chunk) => {
    stderr += chunk;
  });
  const done = new Promise((resolveDone, rejectDone) => {
    child.on("error", (err) => {
      closed = true;
      rejectDone(err);
    });
    child.on("close", (code, signal) => {
      closed = true;
      resolveDone({ status: code, signal, stdout, stderr });
    });
  });
  return { child, done, detached, isClosed: () => closed };
}

async function terminateChildren(procs, releaseFiles = []) {
  for (const file of releaseFiles) {
    try {
      writeFileSync(file, "go\n", "utf8");
    } catch {}
  }
  for (const proc of procs) {
    if (!proc || proc.isClosed()) continue;
    try {
      if (proc.detached && proc.child.pid) {
        process.kill(-proc.child.pid, "SIGTERM");
      } else {
        proc.child.kill("SIGTERM");
      }
    } catch {}
  }
  const deadline = Date.now() + 3000;
  await Promise.all(
    procs.filter(Boolean).map((proc) =>
      Promise.race([
        proc.done.catch(() => null),
        new Promise((r) => setTimeout(r, Math.max(0, deadline - Date.now()))),
      ]),
    ),
  );
  for (const proc of procs) {
    if (!proc || proc.isClosed()) continue;
    try {
      if (proc.detached && proc.child.pid) {
        process.kill(-proc.child.pid, "SIGKILL");
      } else {
        proc.child.kill("SIGKILL");
      }
    } catch {}
  }
  await Promise.all(
    procs.filter(Boolean).map((proc) =>
      Promise.race([
        proc.done.catch(() => null),
        new Promise((r) => setTimeout(r, 1500)),
      ]),
    ),
  );
}

async function waitForFile(filePath, timeoutMs = 15000, proc = null) {
  let earlyExit = null;
  if (proc) {
    proc.done.then((res) => {
      earlyExit = res;
    });
  }
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (existsSync(filePath)) {
      return;
    }
    if (earlyExit) {
      throw new Error(
        `Process exited (status=${earlyExit.status}, signal=${earlyExit.signal}) before creating ${filePath}:\n${earlyExit.stdout}\n${earlyExit.stderr}`,
      );
    }
    await new Promise((r) => setTimeout(r, 15));
  }
  throw new Error(`Timed out waiting for sync file: ${filePath}`);
}

function makeSyncGitWrapper(binDir) {
  const realGit = execFileSync("which", ["git"], { encoding: "utf8" }).trim();
  const wrapper = join(binDir, "git");
  writeFileSync(
    wrapper,
    `#!/usr/bin/env bash
set -euo pipefail
real_git="${realGit}"

has_arg() {
  local needle="$1"
  shift
  local arg
  for arg in "$@"; do
    if [[ "$arg" == "$needle" ]]; then
      return 0
    fi
  done
  return 1
}

if [[ "\${1:-}" == "write-tree" ]]; then
  if [[ -n "\${TEST_WRITE_TREE_LOG:-}" ]]; then
    printf '%s\\n' "\${GIT_INDEX_FILE:-<unset>}" >> "$TEST_WRITE_TREE_LOG"
  fi
  if [[ "\${TEST_SYNC_PHASE:-}" == "before_write_tree" ]]; then
    if [[ -n "\${TEST_ARRIVED_FILE:-}" ]]; then
      : > "$TEST_ARRIVED_FILE"
    fi
    if [[ -n "\${TEST_RELEASE_FILE:-}" ]]; then
      while [[ ! -f "$TEST_RELEASE_FILE" ]]; do
        sleep 0.01
      done
    fi
  fi
  if [[ "\${TEST_HOLD_INDEX_LOCK_FOR_MIGRATIONS:-0}" == "1" ]]; then
    if [[ "\${TEST_ROLE:-}" == "migrations" ]]; then
      lock_path="$("$real_git" rev-parse --absolute-git-dir)/index.lock"
      : > "$lock_path"
      if [[ -n "\${TEST_MIGRATIONS_LOCKED:-}" ]]; then
        : > "$TEST_MIGRATIONS_LOCKED"
      fi
      if [[ -n "\${TEST_PYTHON_WRITE_TREE_DONE:-}" ]]; then
        deadline=$((SECONDS + 15))
        while [[ ! -f "$TEST_PYTHON_WRITE_TREE_DONE" && "$SECONDS" -lt "$deadline" ]]; do
          sleep 0.01
        done
      fi
      rm -f "$lock_path"
      exec "$real_git" "$@"
    else
      if [[ -n "\${TEST_MIGRATIONS_LOCKED:-}" ]]; then
        deadline=$((SECONDS + 15))
        while [[ ! -f "$TEST_MIGRATIONS_LOCKED" && "$SECONDS" -lt "$deadline" ]]; do
          sleep 0.01
        done
      fi
      rc=0
      "$real_git" "$@" || rc=$?
      if [[ -n "\${TEST_PYTHON_WRITE_TREE_DONE:-}" ]]; then
        : > "$TEST_PYTHON_WRITE_TREE_DONE"
      fi
      exit "$rc"
    fi
  fi
fi

"$real_git" "$@"
rc=$?

if [[ "\${TEST_SYNC_PHASE:-}" == "after_read_tree" ]] && has_arg "read-tree" "$@"; then
  if [[ -n "\${TEST_ARRIVED_FILE:-}" ]]; then
    : > "$TEST_ARRIVED_FILE"
  fi
  if [[ -n "\${TEST_RELEASE_FILE:-}" ]]; then
    while [[ ! -f "$TEST_RELEASE_FILE" ]]; do
      sleep 0.01
    done
  fi
fi

exit "$rc"
`,
    "utf8",
  );
  chmodSync(wrapper, 0o755);
  return wrapper;
}

function assertCleanScratchAndGitDir(scratchTmpDir, gitDirs) {
  const leftoverScratch = readdirSync(scratchTmpDir).filter((name) =>
    name.startsWith("python-lint-staged"),
  );
  assert.deepEqual(
    leftoverScratch,
    [],
    `expected no leftover scratch dirs in ${scratchTmpDir}, found: ${leftoverScratch.join(", ")}`,
  );
  for (const gitDir of gitDirs) {
    const badEntries = readdirSync(gitDir).filter(
      (name) => name.includes("python-lint") || name.endsWith(".lock"),
    );
    assert.deepEqual(
      badEntries,
      [],
      `expected no python-lint artifacts or stale locks in ${gitDir}, found: ${badEntries.join(", ")}`,
    );
  }
}

function createGoodAndBadIndexes(repoDir, outDir) {
  const baseIndex = join(repoDir, ".git", "index");
  const badIndex = join(outDir, "bad.index");
  const goodIndex = join(outDir, "good.index");
  copyFileSync(baseIndex, badIndex);
  copyFileSync(baseIndex, goodIndex);

  const probePath = join(repoDir, "scripts", "probe.py");
  const orig = readFileSync(probePath, "utf8");
  writeFileSync(probePath, UNSAFE_DICT_CHECK_LOOKUP, "utf8");
  git(repoDir, ["add", "scripts/probe.py"], fixtureGitEnv({ GIT_INDEX_FILE: badIndex }));

  writeFileSync(probePath, `${VALID_PROBE}\n# good staged change\n`, "utf8");
  git(repoDir, ["add", "scripts/probe.py"], fixtureGitEnv({ GIT_INDEX_FILE: goodIndex }));

  writeFileSync(probePath, orig, "utf8");
  return { badIndex, goodIndex };
}

function makeSyntheticRepo(files, { includeBaseline = false, customPyright = null } = {}) {
  const dir = mkdtempSync(join(tmpdir(), "two-bot-py-lint-test-"));
  git(dir, ["init", "-q", "-b", "main"]);
  git(dir, ["config", "user.email", "test@example.com"]);
  git(dir, ["config", "user.name", "Test"]);
  git(dir, ["config", "commit.gpgsign", "false"]);
  mkdirSync(join(dir, "scripts", "ci"), { recursive: true });
  mkdirSync(join(dir, ".github", "scripts"), { recursive: true });
  mkdirSync(join(dir, ".githooks"), { recursive: true });
  copyFileSync(SCRIPT, join(dir, "scripts", "lint-python.sh"));
  copyFileSync(CHECK_JSON_READS, join(dir, "scripts", "ci", "check_json_reads.py"));
  copyFileSync(RUFF_TOML, join(dir, "ruff.toml"));
  writeFileSync(join(dir, "pyrightconfig.json"), `${customPyright || SYNTHETIC_PYRIGHT}\n`, "utf8");
  writeFileSync(
    join(dir, ".github", "scripts", "pyrightconfig.json"),
    `${SYNTHETIC_GH_PYRIGHT}\n`,
    "utf8",
  );
  copyFileSync(SCRIPT_INTAKE, join(dir, "scripts", "script_intake.py"));
  const hook = join(dir, ".githooks", "pre-commit");
  writeFileSync(
    hook,
    '#!/usr/bin/env bash\nset -euo pipefail\nif [[ -n "${TEST_PREPEND_PATH:-}" ]]; then\n  export PATH="${TEST_PREPEND_PATH}:$PATH"\nfi\nexec bash scripts/lint-python.sh --staged\n',
    "utf8",
  );
  chmodSync(hook, 0o755);
  git(dir, ["config", "core.hooksPath", ".githooks"]);
  for (const [relPath, content] of Object.entries(files)) {
    const absPath = join(dir, relPath);
    mkdirSync(resolve(absPath, ".."), { recursive: true });
    writeFileSync(absPath, content, "utf8");
  }
  if (includeBaseline) {
    const initBase = runLint(dir, ["--update-baseline"]);
    assert.equal(initBase.status, 0, `${initBase.stdout}\n${initBase.stderr}`);
  }
  git(dir, ["add", "."]);
  const initCommit = gitCommit(dir, "init");
  assert.equal(initCommit.status, 0, `${initCommit.stdout}\n${initCommit.stderr}`);
  return dir;
}

const VALID_PROBE = `from __future__ import annotations

from collections.abc import Sequence
from dataclasses import dataclass
from script_intake import (
    expect_list,
    expect_object,
    parse_json,
    require_bool,
    require_nullable_int,
    require_str,
)


@dataclass(frozen=True)
class LiveSequence:
    table: str
    readable: bool
    last_value: int | None


def parse_live_sequences(raw: str) -> list[LiveSequence]:
    rows: list[LiveSequence] = []
    for item in expect_list(parse_json(raw), label="sequences"):
        row = expect_object(item, label="sequence row")
        rows.append(
            LiveSequence(
                table=require_str(row, "table", label="sequence row", non_empty=True),
                readable=require_bool(row, "readable", label="sequence row"),
                last_value=require_nullable_int(row, "last_value", label="sequence row"),
            )
        )
    return rows


def active_values(rows: Sequence[LiveSequence]) -> list[int]:
    return [row.last_value for row in rows if row.last_value is not None]


def validated_dict_lookup(data: dict[str, int] | None, key: str) -> int:
    if isinstance(data, dict) and key in data and isinstance(data[key], int):
        return data[key]
    return 0
`;

const UNSAFE_ISINSTANCE_BEFORE_KEY_LOOP = `from script_intake import expect_list, parse_json


def last_values(raw: str) -> list[int]:
    out: list[int] = []
    for row in expect_list(parse_json(raw)):
        if not isinstance(row, dict) or not isinstance(row["last_value"], int):
            raise ValueError("bad row")
        out.append(row["last_value"])
    return out
`;

const UNSAFE_LEGACY_DECODE_JSON_LOOP = `from script_intake import decode_json, expect_list


def last_values(raw: str) -> list[int]:
    out: list[int] = []
    for row in expect_list(decode_json(raw)):
        if not isinstance(row, dict) or not isinstance(row["last_value"], int):
            raise ValueError("bad row")
        out.append(row["last_value"])
    return out
`;

const UNSAFE_LEGACY_DECODE_JSON_SINGLE = `from script_intake import decode_json


def read_one(raw: str) -> int:
    row = decode_json(raw)
    if not isinstance(row, dict) or not isinstance(row["last_value"], int):
        raise ValueError("bad row")
    return row["last_value"]
`;

const UNSAFE_NULLABLE_LOOP_DICT = `from script_intake import expect_list, parse_json


def last_values(raw: str) -> list[int | None]:
    out: list[int | None] = []
    for row in expect_list(parse_json(raw)):
        if not isinstance(row, dict) or (row["last_value"] is not None and not isinstance(row["last_value"], int)):
            raise ValueError("bad row")
        out.append(row["last_value"])
    return out
`;

const UNSAFE_IS_NONE_DICT = `from script_intake import expect_list, parse_json


def has_null(raw: str) -> bool:
    for row in expect_list(parse_json(raw)):
        if isinstance(row, dict) and row["last_value"] is None:
            return True
    return False
`;

const UNSAFE_FSTRING_DICT = `from script_intake import expect_list, parse_json


def labels(raw: str) -> list[str]:
    out: list[str] = []
    for row in expect_list(parse_json(raw)):
        if isinstance(row, dict):
            out.append(f"{row['last_value']}")
    return out
`;

const UNSAFE_SINGLE_OBJECT_DICT = `from script_intake import parse_json


def read_one(raw: str) -> int:
    row = parse_json(raw)
    if not isinstance(row, dict) or not isinstance(row["last_value"], int):
        raise ValueError("bad row")
    return row["last_value"]
`;

const UNSAFE_SINGLE_OBJECT_FSTRING = `from script_intake import parse_json


def format_one(raw: str) -> str:
    row = parse_json(raw)
    if isinstance(row, dict):
        return f"{row['account_id']}"
    return ""
`;

const UNSAFE_TYPE_IS_DICT = `from script_intake import expect_list, parse_json


def last_values(raw: str) -> list[int]:
    out: list[int] = []
    for row in expect_list(parse_json(raw)):
        if type(row) is not dict or not isinstance(row["last_value"], int):
            raise ValueError("bad row")
        out.append(row["last_value"])
    return out
`;

const UNSAFE_MATCH_DICT = `from script_intake import expect_list, parse_json


def last_values(raw: str) -> list[int]:
    out: list[int] = []
    for row in expect_list(parse_json(raw)):
        match row:
            case dict():
                if isinstance(row["last_value"], int):
                    out.append(row["last_value"])
    return out
`;

const UNSAFE_JSON_LOADS = `import json


def read_last_value(raw: str) -> object:
    return json.loads(raw)["last_value"]
`;

const UNSAFE_JSON_LOAD = `import json
from typing import IO


def read_result_id(response: IO[str]) -> object:
    return json.load(response)["result"]["id"]
`;

const UNSAFE_LOOP_DECODED_LIST = `from script_intake import expect_list, parse_json


def read_values(raw: str) -> list[object]:
    out: list[object] = []
    for row in expect_list(parse_json(raw), label="rows"):
        out.append(row["last_value"])
    return out
`;

const UNSAFE_LOOP_EXPECT_OBJECT = `from script_intake import expect_list, expect_object, parse_json


def read_values(raw: str) -> list[object]:
    out: list[object] = []
    for item in expect_list(parse_json(raw), label="rows"):
        row = expect_object(item, label="row")
        out.append(row["last_value"])
    return out
`;

const UNSAFE_DICT_CHECK_LOOKUP = `from script_intake import parse_json


def read_value(raw: str) -> object:
    row = parse_json(raw)
    if isinstance(row, dict):
        return row["last_value"]
    return None
`;

const UNSAFE_LOOP_DICT_CHECK = `from script_intake import parse_json


def read_values(raw: str) -> list[object]:
    rows = parse_json(raw)
    if not isinstance(rows, list):
        raise ValueError("expected list")
    out: list[object] = []
    for row in rows:
        if not isinstance(row, dict):
            raise ValueError("expected dict")
        if row.get("last_value") is None:
            continue
        out.append(row["last_value"])
    return out
`;

const UNSAFE_SUBPROCESS = `import subprocess


def unsafe_gate() -> bool:
    out = subprocess.run(["true"], capture_output=True)
    return out.returncode == 0
`;

test("repository passes pinned ruff, basedpyright, and rollback probe tests", () => {
  const res = runLint(ROOT, [], fixtureGitEnv({ CI: "true" }));
  assert.equal(res.status, 0, `${res.stdout}\n${res.stderr}`);
});

test("script_intake distinguishes missing last_value from valid null and enforces honest JsonObject runtime", () => {
  const script = `
import sys
sys.path.insert(0, ${JSON.stringify(join(ROOT, "scripts"))})
from script_intake import JsonObject, decode_json, expect_list, expect_object, parse_json, require_field, require_nullable_int

parsed_null = parse_json('{"table":"t","nested":{"last_value":null}}')
assert isinstance(parsed_null, JsonObject) and not isinstance(parsed_null, dict)
nested_obj = require_field(expect_object(parsed_null), "nested")
assert isinstance(nested_obj, JsonObject) and not isinstance(nested_obj, dict)
assert require_nullable_int(expect_object(nested_obj), "last_value", label="sequence row") is None

ok_int = expect_object(parse_json('{"table":"t","last_value":42}'), label="sequence row")
assert require_nullable_int(ok_int, "last_value", label="sequence row") == 42

missing = expect_object(parse_json('{"table":"t"}'), label="sequence row")
try:
    require_nullable_int(missing, "last_value", label="sequence row")
except ValueError as err:
    assert "missing required field 'last_value'" in str(err), str(err)
else:
    raise AssertionError("expected ValueError on missing last_value")

def widened(row: object) -> int:
    if not isinstance(row, dict) or not isinstance(row["last_value"], int):
        raise ValueError("bad row")
    return row["last_value"]

for sample in (parse_json("{}"), expect_list(parse_json("[{}]"))[0], expect_list(decode_json("[{}]"))[0]):
    assert isinstance(sample, JsonObject)
    try:
        widened(sample)
    except ValueError as err:
        assert "bad row" in str(err)
    else:
        raise AssertionError("expected ValueError from widened helper")

legacy = decode_json('{"k": 1}')
assert isinstance(legacy, dict) and legacy["k"] == 1
`;
  const res = spawnSync("python3", ["-I", "-B", "-c", script], {
    cwd: ROOT,
    env: fixtureGitEnv(),
    encoding: "utf8",
  });
  assert.equal(res.status, 0, `${res.stdout}\n${res.stderr}`);
});

test("real git commit and full lint refuse unsafe JSON lookups while valid controls pass under 3 seconds", () => {
  const dir = makeSyntheticRepo({
    "scripts/probe.py": VALID_PROBE,
    ".github/scripts/zz_loop.py": VALID_PROBE,
  });
  try {
    const cases = [
      ["json.loads subscript", UNSAFE_JSON_LOADS, /TID251|reportAny/],
      ["json.load nested subscript", UNSAFE_JSON_LOAD, /TID251|reportAny/],
      ["loop over decoded list subscript", UNSAFE_LOOP_DECODED_LIST, /reportIndexIssue/],
      ["loop over expect_object subscript", UNSAFE_LOOP_EXPECT_OBJECT, /reportIndexIssue/],
      ["dict check then unchecked lookup", UNSAFE_DICT_CHECK_LOOKUP, /reportArgumentType|reportUnknown/],
      ["loop with list+dict check then lookup", UNSAFE_LOOP_DICT_CHECK, /reportArgumentType|reportUnknown/],
      ["isinstance(row, dict) before isinstance(row[k], int)", UNSAFE_ISINSTANCE_BEFORE_KEY_LOOP, /reportArgumentType|reportCallIssue/],
      ["legacy decode_json loop in new script", UNSAFE_LEGACY_DECODE_JSON_LOOP, /TID251/],
      ["legacy decode_json single object in new script", UNSAFE_LEGACY_DECODE_JSON_SINGLE, /TID251/],
      ["nullable loop dict lookup", UNSAFE_NULLABLE_LOOP_DICT, /reportArgumentType|reportCallIssue/],
      ["dict check with is None lookup", UNSAFE_IS_NONE_DICT, /reportArgumentType|reportCallIssue/],
      ["dict check with f-string lookup", UNSAFE_FSTRING_DICT, /reportArgumentType|reportCallIssue/],
      ["single decoded object dict lookup", UNSAFE_SINGLE_OBJECT_DICT, /reportArgumentType|reportCallIssue/],
      ["single decoded object f-string other field", UNSAFE_SINGLE_OBJECT_FSTRING, /reportArgumentType|reportCallIssue/],
      ["type(row) is not dict bypass", UNSAFE_TYPE_IS_DICT, /reportUnnecessaryComparison/],
      ["match case dict() bypass", UNSAFE_MATCH_DICT, /reportUnnecessaryComparison|reportUnreachable/],
      ["unchecked subprocess.run", UNSAFE_SUBPROCESS, /PLW1510/],
    ];
    for (const [label, source, pattern] of cases) {
      writeFileSync(join(dir, "scripts", "probe.py"), source, "utf8");
      git(dir, ["add", "scripts/probe.py"]);
      const commitRes = gitCommit(dir, `bad: ${label}`);
      assert.notEqual(commitRes.status, 0, `expected git commit to refuse: ${label}`);
      assert.match(commitRes.stdout + commitRes.stderr, pattern, label);

      const fullRes = runLint(dir);
      assert.notEqual(fullRes.status, 0, `expected full lint to refuse: ${label}`);
      assert.match(fullRes.stdout + fullRes.stderr, pattern, label);
    }

    // Valid control with mixed index/worktree: staged valid edit commits cleanly even if worktree is broken.
    writeFileSync(join(dir, "scripts", "probe.py"), `${VALID_PROBE}\n`, "utf8");
    git(dir, ["add", "scripts/probe.py"]);
    writeFileSync(join(dir, "scripts", "probe.py"), UNSAFE_ISINSTANCE_BEFORE_KEY_LOOP, "utf8");

    const t0 = performance.now();
    const okCommit = gitCommit(dir, "valid control with broken worktree");
    const elapsedMs = performance.now() - t0;
    assert.equal(okCommit.status, 0, `${okCommit.stdout}\n${okCommit.stderr}`);
    assert.ok(elapsedMs < 3000, `real git commit took ${elapsedMs.toFixed(1)} ms (>= 3000 ms)`);

    // Reverse mixed index/worktree: staged broken edit fails commit even if worktree is clean.
    git(dir, ["add", "scripts/probe.py"]);
    writeFileSync(join(dir, "scripts", "probe.py"), VALID_PROBE, "utf8");
    const badCommit = gitCommit(dir, "broken staged with clean worktree");
    assert.notEqual(badCommit.status, 0, "staged unsafe lookup must fail git commit even when worktree is clean");
    git(dir, ["add", "scripts/probe.py"]);

    // Hidden .github/scripts directory must also refuse the isinstance(row, dict) loop at commit and full lint.
    writeFileSync(join(dir, ".github", "scripts", "zz_loop.py"), UNSAFE_ISINSTANCE_BEFORE_KEY_LOOP, "utf8");
    git(dir, ["add", ".github/scripts/zz_loop.py"]);
    const hiddenBadCommit = gitCommit(dir, "bad hidden script loop");
    assert.notEqual(hiddenBadCommit.status, 0, "hidden .github/scripts unsafe lookup must fail git commit");
    assert.match(hiddenBadCommit.stdout + hiddenBadCommit.stderr, /reportArgumentType|reportCallIssue/);

    const hiddenBadFull = runLint(dir);
    assert.notEqual(hiddenBadFull.status, 0, "hidden .github/scripts unsafe lookup must fail full lint");
    assert.match(hiddenBadFull.stdout + hiddenBadFull.stderr, /reportArgumentType|reportCallIssue/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("removing #3580 missing-key guard from rollback_readiness_probe.py fails real git commit and full lint", () => {
  const probeSrc = readFileSync(ROLLBACK_PROBE, "utf8");
  const probeTestSrc = readFileSync(ROLLBACK_PROBE_TEST, "utf8");
  const customPyright = JSON.stringify(
    {
      pythonVersion: "3.11",
      pythonPlatform: "Linux",
      typeCheckingMode: "basic",
      extraPaths: ["scripts"],
      reportAny: "error",
      reportUnknownVariableType: "error",
      reportUnknownArgumentType: "error",
      reportUnknownMemberType: "error",
      baselineFile: ".basedpyright/baseline.json",
      executionEnvironments: [
        {
          root: "scripts/script_intake.py",
          reportAny: "none",
          reportUnknownVariableType: "none",
          reportUnknownArgumentType: "none",
          reportUnknownMemberType: "none",
        },
      ],
    },
    null,
    2,
  );
  const dir = makeSyntheticRepo(
    {
      "scripts/rollback_readiness_probe.py": probeSrc,
      "scripts/test_rollback_readiness_probe.py": probeTestSrc,
      "scripts/test_rollback_readiness_input_limits_acceptance.py": readFileSync(
        ROLLBACK_PROBE_LIMITS_TEST,
        "utf8",
      ),
      "crates/core/src/backup/dump_file.rs": readFileSync(
        join(ROOT, "crates", "core", "src", "backup", "dump_file.rs"),
        "utf8",
      ),
      "wrangler/wrangler.toml": readFileSync(join(ROOT, "wrangler", "wrangler.toml"), "utf8"),
      "crates/bot/src/server.rs": readFileSync(
        join(ROOT, "crates", "bot", "src", "server.rs"),
        "utf8",
      ),
    },
    { includeBaseline: true, customPyright },
  );
  try {
    // Valid control edit on rollback_readiness_probe.py commits under 3 seconds.
    writeFileSync(join(dir, "scripts", "rollback_readiness_probe.py"), `${probeSrc}\n`, "utf8");
    git(dir, ["add", "scripts/rollback_readiness_probe.py"]);
    const t0 = performance.now();
    const validCommit = gitCommit(dir, "valid probe edit");
    const elapsedMs = performance.now() - t0;
    assert.equal(validCommit.status, 0, `${validCommit.stdout}\n${validCommit.stderr}`);
    assert.ok(elapsedMs < 3000, `rollback probe commit took ${elapsedMs.toFixed(1)} ms (>= 3000 ms)`);

    // Removing the #3580 missing-key guard must fail both real git commit and full lint.
    const guardLine = '                or "last_value" not in row\n';
    assert.ok(probeSrc.includes(guardLine), "expected #3580 guard line in rollback_readiness_probe.py");
    writeFileSync(
      join(dir, "scripts", "rollback_readiness_probe.py"),
      probeSrc.replace(guardLine, ""),
      "utf8",
    );
    git(dir, ["add", "scripts/rollback_readiness_probe.py"]);
    const badCommit = gitCommit(dir, "regress #3580");
    assert.notEqual(badCommit.status, 0, "expected real git commit to refuse #3580 regression");
    const badFull = runLint(dir);
    assert.notEqual(badFull.status, 0, "expected full lint to refuse #3580 regression");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("tests/experiment-3468/same_tests.py has no unreachable tail hiding type errors", () => {
  const customPyright = JSON.stringify(
    {
      pythonVersion: "3.11",
      pythonPlatform: "Linux",
      typeCheckingMode: "basic",
      extraPaths: ["scripts", "tests/experiment-3468"],
      reportAny: "error",
      reportUnknownVariableType: "error",
      reportUnknownArgumentType: "error",
      reportUnknownMemberType: "error",
      baselineFile: ".basedpyright/baseline.json",
    },
    null,
    2,
  );
  const sameSrc = readFileSync(SAME_TESTS, "utf8");
  const dir = makeSyntheticRepo(
    {
      "tests/experiment-3468/same_tests.py": sameSrc,
      "tests/experiment-3468/replay.py": readFileSync(REPLAY_3468, "utf8"),
      "tests/experiment-3468/history.py": readFileSync(HISTORY_3468, "utf8"),
      "tests/experiment-3468/known-failures.json": readFileSync(KNOWN_FAILURES_3468, "utf8"),
    },
    { includeBaseline: true, customPyright },
  );
  try {
    writeFileSync(
      join(dir, "tests", "experiment-3468", "same_tests.py"),
      `${sameSrc}\n\ndef broken_tail(x: int) -> int:\n    return "not_an_int"\n`,
      "utf8",
    );
    git(dir, ["add", "tests/experiment-3468/same_tests.py"]);
    const badCommit = gitCommit(dir, "planted type error at bottom of same_tests.py");
    assert.notEqual(badCommit.status, 0, "expected type error after main guard in same_tests.py to fail commit");
    assert.match(badCommit.stdout + badCommit.stderr, /reportReturnType/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("overlapping good and bad indexes before lint and at snapshot cannot falsely approve bad commits", async () => {
  const dir = makeSyntheticRepo({ "scripts/probe.py": VALID_PROBE });
  const aux = mkdtempSync(join(tmpdir(), "two-bot-py-lint-race-"));
  const testTmp = join(aux, "tmp");
  const binDir = join(aux, "bin");
  mkdirSync(testTmp, { recursive: true });
  mkdirSync(binDir, { recursive: true });
  makeSyncGitWrapper(binDir);
  const gitDir = git(dir, ["rev-parse", "--absolute-git-dir"]);
  const activeProcs = [];
  const releaseFiles = [];

  try {
    const { badIndex, goodIndex } = createGoodAndBadIndexes(dir, aux);
    const wrappedPath = `${binDir}:${process.env.PATH}`;

    // Case 1: Overlap after read-tree and before ruff/basedpyright.
    const arrived1 = join(aux, "arrived-before-lint");
    const release1 = join(aux, "release-before-lint");
    releaseFiles.push(release1);
    const procA1 = spawnCollect("bash", ["scripts/lint-python.sh", "--staged"], {
      cwd: dir,
      env: fixtureGitEnv({
        TMPDIR: testTmp,
        PATH: wrappedPath,
        GIT_INDEX_FILE: badIndex,
        TEST_SYNC_PHASE: "after_read_tree",
        TEST_ARRIVED_FILE: arrived1,
        TEST_RELEASE_FILE: release1,
      }),
    });
    activeProcs.push(procA1);
    await waitForFile(arrived1, 15000, procA1);

    const resB1 = runLint(dir, ["--staged"], fixtureGitEnv({
      TMPDIR: testTmp,
      GIT_INDEX_FILE: goodIndex,
    }));
    assert.equal(resB1.status, 0, `good index failed while bad overlapped: ${resB1.stdout}\n${resB1.stderr}`);

    writeFileSync(release1, "go\n", "utf8");
    const resA1 = await procA1.done;
    assert.notEqual(resA1.status, 0, "bad index must still fail when good index overlaps before lint");
    assert.match(resA1.stdout + resA1.stderr, /reportArgumentType|reportUnknownVariableType/);
    assertCleanScratchAndGitDir(testTmp, [gitDir]);

    // Case 2: Overlap at snapshot (after index copy, before git write-tree).
    // Also hold bad.index.lock to prove write-tree uses its isolated snapshot copy.
    const arrived2 = join(aux, "arrived-at-snapshot");
    const release2 = join(aux, "release-at-snapshot");
    releaseFiles.push(release2);
    const writeTreeLog = join(aux, "write-tree.log");
    const badLock = `${badIndex}.lock`;
    const procA2 = spawnCollect("bash", ["scripts/lint-python.sh", "--staged"], {
      cwd: dir,
      env: fixtureGitEnv({
        TMPDIR: testTmp,
        PATH: wrappedPath,
        GIT_INDEX_FILE: badIndex,
        TEST_SYNC_PHASE: "before_write_tree",
        TEST_ARRIVED_FILE: arrived2,
        TEST_RELEASE_FILE: release2,
        TEST_WRITE_TREE_LOG: writeTreeLog,
      }),
    });
    activeProcs.push(procA2);
    await waitForFile(arrived2, 15000, procA2);

    writeFileSync(badLock, "held-by-other-process\n", "utf8");
    let resA2;
    try {
      const resB2 = runLint(dir, ["--staged"], fixtureGitEnv({
        TMPDIR: testTmp,
        PATH: wrappedPath,
        GIT_INDEX_FILE: goodIndex,
        TEST_WRITE_TREE_LOG: writeTreeLog,
      }));
      assert.equal(resB2.status, 0, `good index failed at snapshot overlap: ${resB2.stdout}\n${resB2.stderr}`);

      writeFileSync(release2, "go\n", "utf8");
      resA2 = await procA2.done;
    } finally {
      rmSync(badLock, { force: true });
    }
    assert.notEqual(resA2.status, 0, "bad index must still fail when good index overlaps at snapshot");
    assert.match(resA2.stdout + resA2.stderr, /reportArgumentType|reportUnknownVariableType/);
    assert.doesNotMatch(resA2.stdout + resA2.stderr, /Unable to create.*\.lock/);

    const loggedIndexes = readFileSync(writeTreeLog, "utf8").trim().split("\n");
    assert.equal(loggedIndexes.length, 2, `expected 2 write-tree index entries, got: ${loggedIndexes.join(", ")}`);
    assert.notEqual(loggedIndexes[0], loggedIndexes[1], "snapshot index paths must be distinct per invocation");
    for (const idxPath of loggedIndexes) {
      assert.ok(idxPath.startsWith(testTmp), `expected snapshot index in TMPDIR, got: ${idxPath}`);
      assert.notEqual(idxPath, badIndex);
      assert.notEqual(idxPath, goodIndex);
      assert.ok(!idxPath.includes("python-lint-tree.index"), `must never use fixed python-lint-tree.index: ${idxPath}`);
    }
    assertCleanScratchAndGitDir(testTmp, [gitDir]);
  } finally {
    await terminateChildren(activeProcs, releaseFiles);
    rmSync(dir, { recursive: true, force: true });
    rmSync(aux, { recursive: true, force: true });
  }
});

test("same bad index overlapping twice fails both invocations cleanly without lock errors or leftover scratch", async () => {
  const dir = makeSyntheticRepo({ "scripts/probe.py": VALID_PROBE });
  const aux = mkdtempSync(join(tmpdir(), "two-bot-py-lint-same-bad-"));
  const testTmp = join(aux, "tmp");
  const binDir = join(aux, "bin");
  mkdirSync(testTmp, { recursive: true });
  mkdirSync(binDir, { recursive: true });
  makeSyncGitWrapper(binDir);
  const gitDir = git(dir, ["rev-parse", "--absolute-git-dir"]);
  const activeProcs = [];
  const releaseFiles = [];

  try {
    const { badIndex } = createGoodAndBadIndexes(dir, aux);
    const wrappedPath = `${binDir}:${process.env.PATH}`;

    for (const phase of ["before_write_tree", "after_read_tree"]) {
      const arrivedA = join(aux, `arrived-a-${phase}`);
      const arrivedB = join(aux, `arrived-b-${phase}`);
      const release = join(aux, `release-${phase}`);
      releaseFiles.push(release);
      const writeTreeLog = join(aux, `log-${phase}`);

      const procA = spawnCollect("bash", ["scripts/lint-python.sh", "--staged"], {
        cwd: dir,
        env: fixtureGitEnv({
          TMPDIR: testTmp,
          PATH: wrappedPath,
          GIT_INDEX_FILE: badIndex,
          TEST_SYNC_PHASE: phase,
          TEST_ARRIVED_FILE: arrivedA,
          TEST_RELEASE_FILE: release,
          TEST_WRITE_TREE_LOG: writeTreeLog,
        }),
      });
      const procB = spawnCollect("bash", ["scripts/lint-python.sh", "--staged"], {
        cwd: dir,
        env: fixtureGitEnv({
          TMPDIR: testTmp,
          PATH: wrappedPath,
          GIT_INDEX_FILE: badIndex,
          TEST_SYNC_PHASE: phase,
          TEST_ARRIVED_FILE: arrivedB,
          TEST_RELEASE_FILE: release,
          TEST_WRITE_TREE_LOG: writeTreeLog,
        }),
      });
      activeProcs.push(procA, procB);

      await Promise.all([
        waitForFile(arrivedA, 15000, procA),
        waitForFile(arrivedB, 15000, procB),
      ]);
      writeFileSync(release, "go\n", "utf8");
      const [resA, resB] = await Promise.all([procA.done, procB.done]);

      for (const [name, res] of [
        ["A", resA],
        ["B", resB],
      ]) {
        assert.notEqual(res.status, 0, `${phase} proc ${name} must refuse bad index`);
        const combined = res.stdout + res.stderr;
        assert.match(combined, /reportArgumentType|reportUnknownVariableType/, `${phase} proc ${name} must report real type error`);
        assert.doesNotMatch(combined, /Unable to create.*\.lock/, `${phase} proc ${name} hit lock contention`);
      }

      const logged = readFileSync(writeTreeLog, "utf8").trim().split("\n");
      assert.equal(logged.length, 2);
      assert.notEqual(logged[0], logged[1], `${phase} must isolate snapshot index per process`);
      assertCleanScratchAndGitDir(testTmp, [gitDir]);
    }
  } finally {
    await terminateChildren(activeProcs, releaseFiles);
    rmSync(dir, { recursive: true, force: true });
    rmSync(aux, { recursive: true, force: true });
  }
});

test("real commits, concurrent make staged-python and staged-migrations, and cleanup on SIGTERM", async () => {
  const dir = makeSyntheticRepo({
    "scripts/probe.py": VALID_PROBE,
    "scripts/check-migrations.py": "import sys\nsys.exit(0)\n",
    "Makefile": [
      "SHELL := bash",
      ".PHONY: staged-python staged-migrations staged",
      "staged-python:",
      "\t@bash scripts/lint-python.sh --staged",
      "staged-migrations:",
      "\t@mkdir -p target/staged",
      "\t@tree=$$(TEST_ROLE=migrations git write-tree) && \\",
      "\tGIT_DIR=\"$$(git rev-parse --absolute-git-dir)\" GIT_INDEX_FILE=\"$(CURDIR)/target/staged.index\" \\",
      "\t\tGIT_WORK_TREE=\"$(CURDIR)/target/staged\" git read-tree --reset -u \"$$tree\"",
      "\t@PYTHONDONTWRITEBYTECODE=1 python3 target/staged/scripts/check-migrations.py",
      "staged: staged-python staged-migrations",
      "",
    ].join("\n"),
  });
  const aux = mkdtempSync(join(tmpdir(), "two-bot-py-lint-make-"));
  const testTmp = join(aux, "tmp");
  const binDir = join(aux, "bin");
  mkdirSync(testTmp, { recursive: true });
  mkdirSync(binDir, { recursive: true });
  makeSyncGitWrapper(binDir);
  const gitDir = git(dir, ["rev-parse", "--absolute-git-dir"]);
  const activeProcs = [];
  const releaseFiles = [];

  try {
    // Wire pre-commit hook to run parallel make staged-python + staged-migrations.
    const hook = join(dir, ".githooks", "pre-commit");
    writeFileSync(
      hook,
      '#!/usr/bin/env bash\nset -euo pipefail\nif [[ -n "${TEST_PREPEND_PATH:-}" ]]; then\n  export PATH="${TEST_PREPEND_PATH}:$PATH"\nfi\nexec make --no-print-directory -j2 staged\n',
      "utf8",
    );
    chmodSync(hook, 0o755);

    const wrappedPath = `${binDir}:${process.env.PATH}`;

    // Deterministic index.lock overlap between staged-migrations and staged-python under make -j2.
    writeFileSync(join(dir, "scripts", "probe.py"), `${VALID_PROBE}\n# parallel make ok\n`, "utf8");
    git(dir, ["add", "scripts/probe.py"]);
    const migLocked = join(aux, "mig-locked");
    const pyWriteDone = join(aux, "py-write-done");
    const makeOk = spawnSync("make", ["--no-print-directory", "-j2", "staged"], {
      cwd: dir,
      env: fixtureGitEnv({
        TMPDIR: testTmp,
        PATH: wrappedPath,
        TEST_HOLD_INDEX_LOCK_FOR_MIGRATIONS: "1",
        TEST_MIGRATIONS_LOCKED: migLocked,
        TEST_PYTHON_WRITE_TREE_DONE: pyWriteDone,
      }),
      encoding: "utf8",
    });
    assert.equal(makeOk.status, 0, `parallel make staged failed: ${makeOk.stdout}\n${makeOk.stderr}`);
    assert.ok(existsSync(migLocked), "expected staged-migrations to hold index.lock during overlap");
    assert.ok(existsSync(pyWriteDone), "expected staged-python write-tree to complete while index.lock held");
    assertCleanScratchAndGitDir(testTmp, [gitDir]);

    // Real git commit invoking make -j2 staged passes on valid edit under 3 seconds.
    const t0 = performance.now();
    const okCommit = gitCommit(dir, "valid parallel make commit", fixtureGitEnv({
      TMPDIR: testTmp,
    }));
    const elapsedMs = performance.now() - t0;
    assert.equal(okCommit.status, 0, `${okCommit.stdout}\n${okCommit.stderr}`);
    assert.ok(elapsedMs < 3000, `parallel make git commit took ${elapsedMs.toFixed(1)} ms (>= 3000 ms)`);
    assertCleanScratchAndGitDir(testTmp, [gitDir]);

    // Real git commit invoking make -j2 staged refuses bad last_value lookup cleanly (never index.lock).
    writeFileSync(join(dir, "scripts", "probe.py"), UNSAFE_DICT_CHECK_LOOKUP, "utf8");
    git(dir, ["add", "scripts/probe.py"]);
    const migLockedBad = join(aux, "mig-locked-bad");
    const pyWriteDoneBad = join(aux, "py-write-done-bad");
    const badCommit = gitCommit(dir, "bad parallel make commit", fixtureGitEnv({
      TMPDIR: testTmp,
      TEST_PREPEND_PATH: binDir,
      TEST_HOLD_INDEX_LOCK_FOR_MIGRATIONS: "1",
      TEST_MIGRATIONS_LOCKED: migLockedBad,
      TEST_PYTHON_WRITE_TREE_DONE: pyWriteDoneBad,
    }));
    assert.notEqual(badCommit.status, 0, "parallel make commit must refuse unsafe last_value lookup");
    assert.ok(existsSync(migLockedBad), "expected staged-migrations to hold index.lock during real commit");
    assert.ok(existsSync(pyWriteDoneBad), "expected staged-python write-tree to complete during real commit");
    assert.match(badCommit.stdout + badCommit.stderr, /reportArgumentType|reportUnknownVariableType/);
    assert.doesNotMatch(badCommit.stdout + badCommit.stderr, /Unable to create.*\.lock/);
    assertCleanScratchAndGitDir(testTmp, [gitDir]);

    // Concurrent make staged-python invocations with distinct good/bad indexes do not cross-contaminate.
    const { badIndex, goodIndex } = createGoodAndBadIndexes(dir, aux);
    const makeArrived = join(aux, "make-arrived");
    const makeRelease = join(aux, "make-release");
    releaseFiles.push(makeRelease);
    const makeBad = spawnCollect("make", ["--no-print-directory", "staged-python"], {
      cwd: dir,
      env: fixtureGitEnv({
        TMPDIR: testTmp,
        PATH: wrappedPath,
        GIT_INDEX_FILE: badIndex,
        TEST_SYNC_PHASE: "after_read_tree",
        TEST_ARRIVED_FILE: makeArrived,
        TEST_RELEASE_FILE: makeRelease,
      }),
    });
    activeProcs.push(makeBad);
    await waitForFile(makeArrived, 15000, makeBad);
    const makeGood = spawnSync("make", ["--no-print-directory", "staged-python"], {
      cwd: dir,
      env: fixtureGitEnv({
        TMPDIR: testTmp,
        GIT_INDEX_FILE: goodIndex,
      }),
      encoding: "utf8",
    });
    assert.equal(makeGood.status, 0, `${makeGood.stdout}\n${makeGood.stderr}`);
    writeFileSync(makeRelease, "go\n", "utf8");
    const makeBadRes = await makeBad.done;
    assert.notEqual(makeBadRes.status, 0, "concurrent make staged-python must still fail bad index");
    assert.match(makeBadRes.stdout + makeBadRes.stderr, /reportArgumentType|reportUnknownVariableType/);
    assertCleanScratchAndGitDir(testTmp, [gitDir]);

    // SIGTERM cleans up per-invocation scratch directory with no leftovers or stale locks.
    const termArrived = join(aux, "term-arrived");
    const termRelease = join(aux, "term-never-released");
    const termProc = spawnCollect("bash", ["scripts/lint-python.sh", "--staged"], {
      cwd: dir,
      detached: true,
      env: fixtureGitEnv({
        TMPDIR: testTmp,
        PATH: wrappedPath,
        GIT_INDEX_FILE: badIndex,
        TEST_SYNC_PHASE: "after_read_tree",
        TEST_ARRIVED_FILE: termArrived,
        TEST_RELEASE_FILE: termRelease,
      }),
    });
    activeProcs.push(termProc);
    await waitForFile(termArrived, 15000, termProc);
    const activeScratch = readdirSync(testTmp).filter((name) =>
      name.startsWith("python-lint-staged"),
    );
    assert.equal(activeScratch.length, 1, "expected 1 active scratch dir before SIGTERM");
    process.kill(-termProc.child.pid, "SIGTERM");
    const termRes = await termProc.done;
    assert.notEqual(termRes.status, 0);
    assertCleanScratchAndGitDir(testTmp, [gitDir]);
  } finally {
    await terminateChildren(activeProcs, releaseFiles);
    rmSync(dir, { recursive: true, force: true });
    rmSync(aux, { recursive: true, force: true });
  }
});

test("preserves alternate GIT_INDEX_FILE, --tree, linked worktrees, and staged-only behavior", async () => {
  const dir = makeSyntheticRepo({ "scripts/probe.py": VALID_PROBE });
  const aux = mkdtempSync(join(tmpdir(), "two-bot-py-lint-modes-"));
  const testTmp = join(aux, "tmp");
  const binDir = join(aux, "bin");
  const wtDir = join(aux, "linked-wt");
  mkdirSync(testTmp, { recursive: true });
  mkdirSync(binDir, { recursive: true });
  makeSyncGitWrapper(binDir);
  const mainGitDir = git(dir, ["rev-parse", "--absolute-git-dir"]);
  const activeProcs = [];
  const releaseFiles = [];

  try {
    // 1. Relative alternate GIT_INDEX_FILE from repo root and subdirectory.
    const relBad = "alt-bad.index";
    const relGood = "alt-good.index";
    copyFileSync(join(dir, ".git", "index"), join(dir, relBad));
    copyFileSync(join(dir, ".git", "index"), join(dir, relGood));

    writeFileSync(join(dir, "scripts", "probe.py"), UNSAFE_DICT_CHECK_LOOKUP, "utf8");
    git(dir, ["add", "scripts/probe.py"], fixtureGitEnv({ GIT_INDEX_FILE: relBad }));
    const badTree = git(dir, ["write-tree"], fixtureGitEnv({ GIT_INDEX_FILE: relBad }));

    writeFileSync(join(dir, "scripts", "probe.py"), `${VALID_PROBE}\n# rel good\n`, "utf8");
    git(dir, ["add", "scripts/probe.py"], fixtureGitEnv({ GIT_INDEX_FILE: relGood }));
    const goodTree = git(dir, ["write-tree"], fixtureGitEnv({ GIT_INDEX_FILE: relGood }));

    writeFileSync(join(dir, "scripts", "probe.py"), VALID_PROBE, "utf8");

    const relBadRoot = runLint(dir, ["--staged"], fixtureGitEnv({
      TMPDIR: testTmp,
      GIT_INDEX_FILE: relBad,
    }));
    assert.notEqual(relBadRoot.status, 0, "relative GIT_INDEX_FILE bad must fail");
    assert.match(relBadRoot.stdout + relBadRoot.stderr, /reportArgumentType|reportUnknownVariableType/);

    const relBadSub = spawnSync("bash", ["../scripts/lint-python.sh", "--staged"], {
      cwd: join(dir, "scripts"),
      env: fixtureGitEnv({ TMPDIR: testTmp, GIT_INDEX_FILE: relBad }),
      encoding: "utf8",
    });
    assert.notEqual(relBadSub.status, 0, "relative GIT_INDEX_FILE from subdir must fail");
    assert.match(relBadSub.stdout + relBadSub.stderr, /reportArgumentType|reportUnknownVariableType/);

    const relGoodRoot = runLint(dir, ["--staged"], fixtureGitEnv({
      TMPDIR: testTmp,
      GIT_INDEX_FILE: relGood,
    }));
    assert.equal(relGoodRoot.status, 0, `${relGoodRoot.stdout}\n${relGoodRoot.stderr}`);

    // 2. --tree works with --staged or standalone even when .git/index.lock exists.
    const indexLock = join(mainGitDir, "index.lock");
    writeFileSync(indexLock, "locked\n", "utf8");
    try {
      const stagedBadTree = runLint(dir, ["--staged", "--tree", badTree], fixtureGitEnv({
        TMPDIR: testTmp,
      }));
      assert.notEqual(stagedBadTree.status, 0, "--staged --tree bad must fail");
      assert.match(stagedBadTree.stdout + stagedBadTree.stderr, /reportArgumentType|reportUnknownVariableType/);

      const bareBadTree = runLint(dir, ["--tree", badTree], fixtureGitEnv({
        TMPDIR: testTmp,
      }));
      assert.notEqual(bareBadTree.status, 0, "--tree bad must fail");
      assert.match(bareBadTree.stdout + bareBadTree.stderr, /reportArgumentType|reportUnknownVariableType/);

      const stagedGoodTree = runLint(dir, ["--staged", "--tree", goodTree], fixtureGitEnv({
        TMPDIR: testTmp,
      }));
      assert.equal(stagedGoodTree.status, 0, `${stagedGoodTree.stdout}\n${stagedGoodTree.stderr}`);

      const invalidTree = runLint(dir, ["--staged", "--tree", "0000000000000000000000000000000000000000"], fixtureGitEnv({
        TMPDIR: testTmp,
      }));
      assert.notEqual(invalidTree.status, 0, "invalid --tree must fail closed");
    } finally {
      rmSync(indexLock, { force: true });
    }
    rmSync(join(dir, relBad), { force: true });
    rmSync(join(dir, relGood), { force: true });

    // 3. Staged-only skips lint when only non-Python file is staged despite broken worktree.
    writeFileSync(join(dir, "scripts", "probe.py"), UNSAFE_DICT_CHECK_LOOKUP, "utf8");
    writeFileSync(join(dir, "README.md"), "docs change\n", "utf8");
    git(dir, ["add", "README.md"]);
    const nonPyCommit = gitCommit(dir, "docs only commit with broken worktree", fixtureGitEnv({
      TMPDIR: testTmp,
    }));
    assert.equal(nonPyCommit.status, 0, `${nonPyCommit.stdout}\n${nonPyCommit.stderr}`);
    writeFileSync(join(dir, "scripts", "probe.py"), VALID_PROBE, "utf8");

    // 4. Linked worktree overlapping real commits (including git commit --only <path>).
    git(dir, ["worktree", "add", "-q", "-b", "wt-branch", wtDir]);
    const wtGitDir = git(wtDir, ["rev-parse", "--absolute-git-dir"]);

    writeFileSync(join(dir, "scripts", "probe.py"), UNSAFE_DICT_CHECK_LOOKUP, "utf8");
    git(dir, ["add", "scripts/probe.py"]);

    writeFileSync(join(wtDir, "scripts", "probe.py"), `${VALID_PROBE}\n# linked wt edit\n`, "utf8");

    const wtArrived = join(aux, "wt-arrived");
    const wtRelease = join(aux, "wt-release");
    releaseFiles.push(wtRelease);
    const mainBadCommit = spawnCollect("git", ["commit", "-m", "main bad commit"], {
      cwd: dir,
      env: fixtureGitEnv({
        TMPDIR: testTmp,
        TEST_PREPEND_PATH: binDir,
        TEST_SYNC_PHASE: "after_read_tree",
        TEST_ARRIVED_FILE: wtArrived,
        TEST_RELEASE_FILE: wtRelease,
      }),
    });
    activeProcs.push(mainBadCommit);
    await waitForFile(wtArrived, 15000, mainBadCommit);

    // Linked worktree uses git commit --only (alternate next-index-*.lock) while main commit is paused.
    const wtOnlyGood = gitCommit(
      wtDir,
      "linked wt path-only valid commit",
      fixtureGitEnv({ TMPDIR: testTmp }),
      ["--only", "--", "scripts/probe.py"],
    );
    assert.equal(wtOnlyGood.status, 0, `${wtOnlyGood.stdout}\n${wtOnlyGood.stderr}`);

    writeFileSync(wtRelease, "go\n", "utf8");
    const mainBadRes = await mainBadCommit.done;
    assert.notEqual(mainBadRes.status, 0, "main bad commit must still fail after linked wt commit");
    assert.match(mainBadRes.stdout + mainBadRes.stderr, /reportArgumentType|reportUnknownVariableType/);

    // Linked worktree path-only bad commit must also fail.
    writeFileSync(join(wtDir, "scripts", "probe.py"), UNSAFE_DICT_CHECK_LOOKUP, "utf8");
    const wtOnlyBad = gitCommit(
      wtDir,
      "linked wt path-only bad commit",
      fixtureGitEnv({ TMPDIR: testTmp }),
      ["--only", "--", "scripts/probe.py"],
    );
    assert.notEqual(wtOnlyBad.status, 0, "linked wt path-only bad commit must fail");
    assert.match(wtOnlyBad.stdout + wtOnlyBad.stderr, /reportArgumentType|reportUnknownVariableType/);

    assertCleanScratchAndGitDir(testTmp, [mainGitDir, wtGitDir]);
  } finally {
    await terminateChildren(activeProcs, releaseFiles);
    rmSync(dir, { recursive: true, force: true });
    rmSync(aux, { recursive: true, force: true });
  }
});

test("staged deletions, rename-away, and deleted imported modules trigger full checks without nonexistent paths", () => {
  const customPyright = JSON.stringify(
    {
      pythonVersion: "3.11",
      pythonPlatform: "Linux",
      typeCheckingMode: "basic",
      extraPaths: ["scripts"],
      reportAny: "error",
      reportUnknownVariableType: "error",
      reportUnknownArgumentType: "error",
      reportUnknownMemberType: "error",
      reportUnnecessaryComparison: "error",
      reportUnreachable: "error",
      baselineFile: ".basedpyright/baseline.json",
      executionEnvironments: [
        {
          root: "scripts/script_intake.py",
          reportAny: "none",
          reportUnknownVariableType: "none",
          reportUnknownArgumentType: "none",
          reportUnknownMemberType: "none",
        },
      ],
    },
    null,
    2,
  );
  const dir = makeSyntheticRepo(
    {
      "scripts/helper_mod.py": "def value() -> int:\n    return 7\n",
      "scripts/caller_mod.py": "from helper_mod import value\n\n\ndef read() -> int:\n    return value()\n",
      "scripts/baselined.py": "def bad() -> int:\n    return 'not_an_int'\n",
      "notes.txt": "keep\n",
    },
    { includeBaseline: true, customPyright },
  );
  try {
    // 1. Deletion-only .basedpyright/baseline.json commit with working copy intact must fail commit and --tree.
    git(dir, ["rm", "--cached", ".basedpyright/baseline.json"]);
    assert.ok(existsSync(join(dir, ".basedpyright", "baseline.json")), "working copy baseline must stay intact");
    const delBaseTree = git(dir, ["write-tree"]);
    const delBaseCommit = gitCommit(dir, "delete baseline only");
    assert.notEqual(delBaseCommit.status, 0, "deletion-only baseline commit must fail");
    assert.match(delBaseCommit.stdout + delBaseCommit.stderr, /reportReturnType/);

    const delBaseTreeRes = runLint(dir, ["--staged", "--tree", delBaseTree]);
    assert.notEqual(delBaseTreeRes.status, 0, "--staged --tree must fail on deletion-only baseline tree");
    assert.match(delBaseTreeRes.stdout + delBaseTreeRes.stderr, /reportReturnType/);

    const bareDelBaseTreeRes = runLint(dir, ["--tree", delBaseTree]);
    assert.notEqual(bareDelBaseTreeRes.status, 0, "--tree must fail on deletion-only baseline tree");

    const savedBaseline = readFileSync(join(dir, ".basedpyright", "baseline.json"), "utf8");
    rmSync(join(dir, ".basedpyright", "baseline.json"));
    const delBaseFull = runLint(dir);
    assert.notEqual(delBaseFull.status, 0, "full lint must fail when baseline is removed");
    assert.match(delBaseFull.stdout + delBaseFull.stderr, /reportReturnType/);
    writeFileSync(join(dir, ".basedpyright", "baseline.json"), savedBaseline, "utf8");
    git(dir, ["reset", "--", ".basedpyright/baseline.json"]);

    // 2. Deletion-only imported .py module (working copy intact) fails without passing nonexistent path.
    git(dir, ["rm", "--cached", "scripts/helper_mod.py"]);
    assert.ok(existsSync(join(dir, "scripts", "helper_mod.py")));
    const delPyTree = git(dir, ["write-tree"]);
    const delPyCommit = gitCommit(dir, "delete imported helper module");
    assert.notEqual(delPyCommit.status, 0, "deleting an imported .py module must fail commit");
    const delPyOut = delPyCommit.stdout + delPyCommit.stderr;
    assert.match(delPyOut, /reportMissingImports|helper_mod/);
    assert.doesNotMatch(delPyOut, /No such file or directory/i);

    const delPyTreeRes = runLint(dir, ["--tree", delPyTree]);
    assert.notEqual(delPyTreeRes.status, 0, "--tree must fail on deleted imported module");
    git(dir, ["reset", "--", "scripts/helper_mod.py"]);

    // 3. Rename-away of imported .py module fails without passing nonexistent old path.
    git(dir, ["mv", "scripts/helper_mod.py", "scripts/helper_moved.py"]);
    const mvCommit = gitCommit(dir, "rename away imported helper module");
    assert.notEqual(mvCommit.status, 0, "rename-away of imported module must fail commit");
    const mvOut = mvCommit.stdout + mvCommit.stderr;
    assert.match(mvOut, /reportMissingImports|helper_mod/);
    assert.doesNotMatch(mvOut, /No such file or directory/i);
    git(dir, ["mv", "scripts/helper_moved.py", "scripts/helper_mod.py"]);

    // 4. Deletion-only non-Python file still commits cleanly.
    git(dir, ["rm", "--cached", "notes.txt"]);
    const delDocCommit = gitCommit(dir, "delete non-python file only");
    assert.equal(delDocCommit.status, 0, `${delDocCommit.stdout}\n${delDocCommit.stderr}`);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("forced assertion failure during overlap terminates paused child promptly and leaves no waiting processes", async () => {
  const dir = makeSyntheticRepo({ "scripts/probe.py": VALID_PROBE });
  const aux = mkdtempSync(join(tmpdir(), "two-bot-py-lint-forced-fail-"));
  const testTmp = join(aux, "tmp");
  const binDir = join(aux, "bin");
  mkdirSync(testTmp, { recursive: true });
  mkdirSync(binDir, { recursive: true });
  makeSyncGitWrapper(binDir);
  const gitDir = git(dir, ["rev-parse", "--absolute-git-dir"]);

  const activeProcs = [];
  const releaseFiles = [];
  let pausedProc = null;
  let caught = null;
  let cleanupMs = 0;

  try {
    const { badIndex } = createGoodAndBadIndexes(dir, aux);
    const arrived = join(aux, "forced-arrived");
    const release = join(aux, "forced-release");
    releaseFiles.push(release);
    pausedProc = spawnCollect("bash", ["scripts/lint-python.sh", "--staged"], {
      cwd: dir,
      detached: true,
      env: fixtureGitEnv({
        TMPDIR: testTmp,
        PATH: `${binDir}:${process.env.PATH}`,
        GIT_INDEX_FILE: badIndex,
        TEST_SYNC_PHASE: "after_read_tree",
        TEST_ARRIVED_FILE: arrived,
        TEST_RELEASE_FILE: release,
      }),
    });
    activeProcs.push(pausedProc);
    await waitForFile(arrived, 15000, pausedProc);

    assert.fail("forced good-index assertion failure before release");
  } catch (err) {
    caught = err;
  } finally {
    const t0 = performance.now();
    await terminateChildren(activeProcs, releaseFiles);
    cleanupMs = performance.now() - t0;
    assertCleanScratchAndGitDir(testTmp, [gitDir]);
    rmSync(dir, { recursive: true, force: true });
    rmSync(aux, { recursive: true, force: true });
  }

  assert.ok(caught && /forced good-index assertion failure/.test(String(caught.message)));
  assert.ok(pausedProc && pausedProc.isClosed(), "paused child must be closed after forced failure cleanup");
  assert.ok(cleanupMs < 3000, `forced failure cleanup took ${cleanupMs.toFixed(1)} ms (>= 3000 ms)`);
  assert.throws(() => process.kill(pausedProc.child.pid, 0), /ESRCH/);
  assert.throws(() => process.kill(-pausedProc.child.pid, 0), /ESRCH/);
});

test("fixture helpers strip an inherited GIT_INDEX_FILE so external staged state is never mutated", () => {
  const probe = mkdtempSync(join(tmpdir(), "two-bot-ext-index-"));
  const prevIndex = process.env.GIT_INDEX_FILE;
  let synthDir = null;
  try {
    git(probe, ["init", "-q", "-b", "main"]);
    writeFileSync(join(probe, "keep.txt"), "external\n", "utf8");
    git(probe, ["add", "keep.txt"]);
    const extIndex = join(probe, ".git", "index");
    const before = readFileSync(extIndex);

    process.env.GIT_INDEX_FILE = extIndex;
    synthDir = makeSyntheticRepo({ "scripts/probe.py": VALID_PROBE });
    const after = readFileSync(extIndex);
    assert.deepEqual(after, before, "inherited GIT_INDEX_FILE must not be modified by fixture repo setup");
  } finally {
    if (prevIndex === undefined) {
      delete process.env.GIT_INDEX_FILE;
    } else {
      process.env.GIT_INDEX_FILE = prevIndex;
    }
    if (synthDir) rmSync(synthDir, { recursive: true, force: true });
    rmSync(probe, { recursive: true, force: true });
  }
});

test("legacy exempted scripts, local wrappers, live sweeper, and new smoke/test/acceptance files refuse unchecked JSON lookups", () => {
  const auditPath = join(ROOT, "scripts", "ci", "music_room_audit.py");
  const auditSrc = readFileSync(auditPath, "utf8");
  const probeSrc = readFileSync(ROLLBACK_PROBE, "utf8");
  const sweepPath = join(ROOT, ".github", "scripts", "test_site_sweep.py");
  const sweepSrc = readFileSync(sweepPath, "utf8");

  const customPyright = JSON.stringify(
    {
      pythonVersion: "3.11",
      pythonPlatform: "Linux",
      typeCheckingMode: "basic",
      extraPaths: ["scripts", "scripts/ci", ".github/scripts"],
      reportAny: "error",
      reportUnknownVariableType: "error",
      reportUnknownArgumentType: "error",
      reportUnknownMemberType: "error",
      reportUnnecessaryComparison: "error",
      reportUnreachable: "error",
      baselineFile: ".basedpyright/baseline.json",
      executionEnvironments: [
        {
          root: "scripts/script_intake.py",
          reportAny: "none",
          reportUnknownVariableType: "none",
          reportUnknownArgumentType: "none",
          reportUnknownMemberType: "none",
        },
      ],
    },
    null,
    2,
  );
  const ghPyrightWithBaseline = JSON.stringify(
    {
      pythonVersion: "3.11",
      pythonPlatform: "Linux",
      typeCheckingMode: "basic",
      extraPaths: [".", "../../scripts"],
      reportAny: "error",
      reportUnknownVariableType: "error",
      reportUnknownArgumentType: "error",
      reportUnknownMemberType: "error",
      reportUnnecessaryComparison: "error",
      reportUnreachable: "error",
      baselineFile: "../../.basedpyright/github-scripts-baseline.json",
    },
    null,
    2,
  );

  const dir = makeSyntheticRepo(
    {
      "scripts/ci/music_room_audit.py": auditSrc,
      "scripts/rollback_readiness_probe.py": probeSrc,
      ".github/scripts/test_site_sweep.py": sweepSrc,
    },
    { includeBaseline: true, customPyright },
  );
  try {
    writeFileSync(
      join(dir, ".github", "scripts", "pyrightconfig.json"),
      `${ghPyrightWithBaseline}\n`,
      "utf8",
    );
    const refreshBase = runLint(dir, ["--update-baseline"]);
    assert.equal(refreshBase.status, 0, `${refreshBase.stdout}\n${refreshBase.stderr}`);
    git(dir, ["add", "."]);
    const baseCommit = gitCommit(dir, "baseline with github scripts config");
    assert.equal(baseCommit.status, 0, `${baseCommit.stdout}\n${baseCommit.stderr}`);

    // 1. Existing TID251-exempted decode_json caller (scripts/ci/music_room_audit.py): exact #8061770486 reproducer.
    const auditBad = `${auditSrc}

def _zz_read(raw: str) -> int:
    row = decode_json(raw)
    if isinstance(row, dict) and isinstance(row["last_value"], int):
        return row["last_value"]
    raise ValueError("bad row")
`;
    writeFileSync(join(dir, "scripts", "ci", "music_room_audit.py"), auditBad, "utf8");
    git(dir, ["add", "scripts/ci/music_room_audit.py"]);
    const auditCommit = gitCommit(dir, "bad: music_room_audit _zz_read");
    assert.notEqual(auditCommit.status, 0, "music_room_audit.py _zz_read must fail real git commit");
    assert.match(auditCommit.stdout + auditCommit.stderr, /unsafe-json-read/);

    const auditFull = runLint(dir);
    assert.notEqual(auditFull.status, 0, "music_room_audit.py _zz_read must fail full lint");
    assert.match(auditFull.stdout + auditFull.stderr, /unsafe-json-read/);

    // Valid typed control appended to scripts/ci/music_room_audit.py passes both commit and full lint.
    const auditGood = `${auditSrc}

def _zz_typed_read(raw: str) -> int | None:
    from script_intake import expect_object, parse_json, require_nullable_int

    row = expect_object(parse_json(raw), label="row")
    return require_nullable_int(row, "last_value", label="row")
`;
    writeFileSync(join(dir, "scripts", "ci", "music_room_audit.py"), auditGood, "utf8");
    git(dir, ["add", "scripts/ci/music_room_audit.py"]);
    const auditGoodCommit = gitCommit(dir, "valid: music_room_audit typed control");
    assert.equal(auditGoodCommit.status, 0, `${auditGoodCommit.stdout}\n${auditGoodCommit.stderr}`);
    const auditGoodFull = runLint(dir);
    assert.equal(auditGoodFull.status, 0, `${auditGoodFull.stdout}\n${auditGoodFull.stderr}`);

    // 2. Existing decode_legacy_json caller + local _loads_bounded wrapper (scripts/rollback_readiness_probe.py).
    for (const [label, fnBody] of [
      [
        "direct decode_legacy_json",
        `def _zz_read(raw: str) -> int:\n    row = decode_legacy_json(raw)\n    if isinstance(row, dict) and isinstance(row["last_value"], int):\n        return row["last_value"]\n    raise ValueError("bad row")\n`,
      ],
      [
        "local _loads_bounded wrapper",
        `def _zz_read(raw: str) -> int:\n    row = _loads_bounded(raw)\n    if isinstance(row, dict) and isinstance(row["last_value"], int):\n        return row["last_value"]\n    raise ValueError("bad row")\n`,
      ],
    ]) {
      writeFileSync(
        join(dir, "scripts", "rollback_readiness_probe.py"),
        `${probeSrc}\n\n${fnBody}`,
        "utf8",
      );
      git(dir, ["add", "scripts/rollback_readiness_probe.py"]);
      const probeBadCommit = gitCommit(dir, `bad: rollback_readiness_probe ${label}`);
      assert.notEqual(probeBadCommit.status, 0, `rollback_readiness_probe.py ${label} must fail commit`);
      assert.match(probeBadCommit.stdout + probeBadCommit.stderr, /unsafe-json-read/, label);

      const probeBadFull = runLint(dir);
      assert.notEqual(probeBadFull.status, 0, `rollback_readiness_probe.py ${label} must fail full lint`);
      assert.match(probeBadFull.stdout + probeBadFull.stderr, /unsafe-json-read/, label);
    }
    writeFileSync(join(dir, "scripts", "rollback_readiness_probe.py"), probeSrc, "utf8");
    git(dir, ["add", "scripts/rollback_readiness_probe.py"]);

    // 3. Live sweeper (.github/scripts/test_site_sweep.py) must not be exempted by test_* globs.
    for (const [label, snippet, pattern] of [
      [
        "importing decode_json",
        `def _zz_read(raw: str) -> int:\n    from script_intake import decode_json\n    row = decode_json(raw)\n    if isinstance(row, dict) and isinstance(row["last_value"], int):\n        return row["last_value"]\n    raise ValueError("bad row")\n`,
        /TID251/,
      ],
      [
        "calling json.loads",
        `def _zz_read(raw: str) -> int:\n    row = json.loads(raw)\n    if isinstance(row, dict) and isinstance(row["last_value"], int):\n        return row["last_value"]\n    raise ValueError("bad row")\n`,
        /TID251/,
      ],
      [
        "unchecked parse_json dict lookup",
        `def _zz_read(raw: str) -> int:\n    row = parse_json(raw)\n    if isinstance(row, dict) and isinstance(row["last_value"], int):\n        return row["last_value"]\n    raise ValueError("bad row")\n`,
        /reportUnnecessaryComparison|reportUnreachable|reportArgumentType|reportCallIssue/,
      ],
    ]) {
      writeFileSync(
        join(dir, ".github", "scripts", "test_site_sweep.py"),
        `${sweepSrc}\n\n${snippet}`,
        "utf8",
      );
      git(dir, ["add", ".github/scripts/test_site_sweep.py"]);
      const sweepCommit = gitCommit(dir, `bad: test_site_sweep ${label}`);
      assert.notEqual(sweepCommit.status, 0, `test_site_sweep.py ${label} must fail commit`);
      assert.match(sweepCommit.stdout + sweepCommit.stderr, pattern, label);

      const sweepFull = runLint(dir);
      assert.notEqual(sweepFull.status, 0, `test_site_sweep.py ${label} must fail full lint`);
      assert.match(sweepFull.stdout + sweepFull.stderr, pattern, label);
    }
    writeFileSync(join(dir, ".github", "scripts", "test_site_sweep.py"), sweepSrc, "utf8");
    git(dir, ["add", ".github/scripts/test_site_sweep.py"]);

    // 4. New *_smoke.py, *_acceptance.py, *_selftest.py, and test_*.py files in both trees refuse legacy decoders.
    const newPaths = [
      "scripts/zz_smoke.py",
      ".github/scripts/zz_smoke.py",
      "scripts/zz_acceptance.py",
      "scripts/zz_selftest.py",
      "scripts/test_zz_new.py",
      ".github/scripts/tests/test_zz_new.py",
    ];
    for (const relPath of newPaths) {
      const absPath = join(dir, relPath);
      mkdirSync(resolve(absPath, ".."), { recursive: true });
      writeFileSync(absPath, UNSAFE_LEGACY_DECODE_JSON_SINGLE, "utf8");
      git(dir, ["add", relPath]);
      const badNewCommit = gitCommit(dir, `bad new file ${relPath}`);
      assert.notEqual(badNewCommit.status, 0, `new ${relPath} with decode_json must fail commit`);
      assert.match(badNewCommit.stdout + badNewCommit.stderr, /TID251/, relPath);

      const badNewFull = runLint(dir);
      assert.notEqual(badNewFull.status, 0, `new ${relPath} with decode_json must fail full lint`);
      assert.match(badNewFull.stdout + badNewFull.stderr, /TID251/, relPath);

      git(dir, ["rm", "-f", relPath]);
    }

    // Valid new smoke and test files (including assert in test_*.py) pass both commit and full lint.
    writeFileSync(join(dir, "scripts", "zz_smoke.py"), VALID_PROBE, "utf8");
    writeFileSync(join(dir, ".github", "scripts", "zz_smoke.py"), VALID_PROBE, "utf8");
    writeFileSync(
      join(dir, "scripts", "test_zz_new.py"),
      `${VALID_PROBE}\n\ndef test_smoke() -> None:\n    assert len(parse_live_sequences('[{"table":"t","readable":true,"last_value":null}]')) == 1\n`,
      "utf8",
    );
    git(dir, ["add", "scripts/zz_smoke.py", ".github/scripts/zz_smoke.py", "scripts/test_zz_new.py"]);
    const validNewCommit = gitCommit(dir, "valid new smoke and test files");
    assert.equal(validNewCommit.status, 0, `${validNewCommit.stdout}\n${validNewCommit.stderr}`);
    const validNewFull = runLint(dir);
    assert.equal(validNewFull.status, 0, `${validNewFull.stdout}\n${validNewFull.stderr}`);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("post-assignment reads, local union wrappers, guard removal, and same-column replacements fail with lint diagnostics", () => {
  const prodSrc = readFileSync(join(ROOT, "scripts", "production_deploy.py"), "utf8");
  const proofSrc = readFileSync(join(ROOT, "scripts", "rollback_proof.py"), "utf8");
  const qaSrc = readFileSync(join(ROOT, "scripts", "qa_cutover_probes.py"), "utf8");
  const burnSrc = readFileSync(join(ROOT, "scripts", "slow_burn_tracker.py"), "utf8");
  const probeSrc = readFileSync(ROLLBACK_PROBE, "utf8");
  const musicDeploySrc = readFileSync(join(ROOT, "wrangler", "scripts", "music-deploy.py"), "utf8");
  const sweepSrc = readFileSync(join(ROOT, ".github", "scripts", "test_site_sweep.py"), "utf8");

  const customPyright = JSON.stringify(
    {
      pythonVersion: "3.11",
      pythonPlatform: "Linux",
      typeCheckingMode: "basic",
      extraPaths: ["scripts", "scripts/ci", ".github/scripts", "wrangler/scripts"],
      reportAny: "error",
      reportUnknownVariableType: "error",
      reportUnknownArgumentType: "error",
      reportUnknownMemberType: "error",
      reportUnnecessaryComparison: "error",
      reportUnreachable: "error",
      baselineFile: ".basedpyright/baseline.json",
      executionEnvironments: [
        {
          root: "scripts/script_intake.py",
          reportAny: "none",
          reportUnknownVariableType: "none",
          reportUnknownArgumentType: "none",
          reportUnknownMemberType: "none",
        },
      ],
    },
    null,
    2,
  );
  const ghPyrightWithBaseline = JSON.stringify(
    {
      pythonVersion: "3.11",
      pythonPlatform: "Linux",
      typeCheckingMode: "basic",
      extraPaths: [".", "../../scripts"],
      reportAny: "error",
      reportUnknownVariableType: "error",
      reportUnknownArgumentType: "error",
      reportUnknownMemberType: "error",
      reportUnnecessaryComparison: "error",
      reportUnreachable: "error",
      baselineFile: "../../.basedpyright/github-scripts-baseline.json",
    },
    null,
    2,
  );

  const dir = makeSyntheticRepo(
    {
      "scripts/production_deploy.py": prodSrc,
      "scripts/rollback_proof.py": proofSrc,
      "scripts/qa_cutover_probes.py": qaSrc,
      "scripts/slow_burn_tracker.py": burnSrc,
      "scripts/rollback_readiness_probe.py": probeSrc,
      "wrangler/scripts/music-deploy.py": musicDeploySrc,
      ".github/scripts/test_site_sweep.py": sweepSrc,
    },
    { includeBaseline: true, customPyright },
  );
  try {
    writeFileSync(
      join(dir, ".github", "scripts", "pyrightconfig.json"),
      `${ghPyrightWithBaseline}\n`,
      "utf8",
    );
    const refreshBase = runLint(dir, ["--update-baseline"]);
    assert.equal(refreshBase.status, 0, `${refreshBase.stdout}\n${refreshBase.stderr}`);
    git(dir, ["add", "."]);
    const baseCommit = gitCommit(dir, "baseline with release scripts");
    assert.equal(baseCommit.status, 0, `${baseCommit.stdout}\n${baseCommit.stderr}`);

    // 1. Adding an unchecked read right after an existing decoder assignment in scripts/production_deploy.py.
    const prodLine = "        report = decode_legacy_json(text, object_pairs_hook=_reject_duplicate_keys)\n";
    assert.ok(prodSrc.includes(prodLine), "expected existing report assignment in production_deploy.py");
    const prodBad = prodSrc.replace(
      prodLine,
      `${prodLine}        if isinstance(report, dict) and report["last_value"] is None:\n            print("no value yet")\n`,
    );
    writeFileSync(join(dir, "scripts", "production_deploy.py"), prodBad, "utf8");
    git(dir, ["add", "scripts/production_deploy.py"]);
    const prodBadCommit = gitCommit(dir, "bad: post-assignment unchecked read in production_deploy");
    assert.notEqual(prodBadCommit.status, 0, "post-assignment unchecked read must fail commit");
    assert.match(prodBadCommit.stdout + prodBadCommit.stderr, /unsafe-json-read/);
    const prodBadFull = runLint(dir);
    assert.notEqual(prodBadFull.status, 0, "post-assignment unchecked read must fail full lint");
    assert.match(prodBadFull.stdout + prodBadFull.stderr, /unsafe-json-read/);

    // Valid guarded control after the same existing assignment passes both commit and full lint.
    const prodGood = prodSrc.replace(
      prodLine,
      `${prodLine}        if isinstance(report, dict) and "last_value" in report and report["last_value"] is None:\n            print("no value yet")\n`,
    );
    writeFileSync(join(dir, "scripts", "production_deploy.py"), prodGood, "utf8");
    git(dir, ["add", "scripts/production_deploy.py"]);
    const prodGoodCommit = gitCommit(dir, "valid: guarded post-assignment read in production_deploy");
    assert.equal(prodGoodCommit.status, 0, `${prodGoodCommit.stdout}\n${prodGoodCommit.stderr}`);
    const prodGoodFull = runLint(dir);
    assert.equal(prodGoodFull.status, 0, `${prodGoodFull.stdout}\n${prodGoodFull.stderr}`);

    // 2. Local wrappers returning union types: rollback_proof (read, gh, first_child_run),
    // qa_cutover_probes (decode), slow_burn_tracker (_load_cache_json), music-deploy (complete_json),
    // and hidden-tree test_site_sweep (http).
    const wrapperChecks = [
      ["scripts/rollback_proof.py", proofSrc, "read(path)", "ProofError"],
      ["scripts/rollback_proof.py", proofSrc, "gh(path)", "ProofError"],
      ["scripts/rollback_proof.py", proofSrc, "first_child_run(path, time.sleep)", "ProofError"],
      ["scripts/qa_cutover_probes.py", qaSrc, "decode(path)", "ValueError"],
      ["scripts/slow_burn_tracker.py", burnSrc, "_load_cache_json(path)", "ValueError"],
      ["wrangler/scripts/music-deploy.py", musicDeploySrc, "complete_json(path)", "ValueError"],
      [".github/scripts/test_site_sweep.py", sweepSrc, "http('GET', path, 'tok')[1]", "ValueError"],
    ];
    for (const [relPath, origSrc, callExpr, errCls] of wrapperChecks) {
      const badSrc = `${origSrc}

def _zz_read(path: str) -> int:
    row = ${callExpr}
    if isinstance(row, dict) and isinstance(row["last_value"], int):
        return row["last_value"]
    raise ${errCls}("bad row")
`;
      writeFileSync(join(dir, relPath), badSrc, "utf8");
      git(dir, ["add", relPath]);
      const cRes = gitCommit(dir, `bad wrapper ${relPath} ${callExpr}`);
      assert.notEqual(cRes.status, 0, `${relPath} ${callExpr} must fail real commit`);
      assert.match(cRes.stdout + cRes.stderr, /unsafe-json-read/, `${relPath} ${callExpr}`);
      const fRes = runLint(dir);
      assert.notEqual(fRes.status, 0, `${relPath} ${callExpr} must fail full lint`);
      assert.match(fRes.stdout + fRes.stderr, /unsafe-json-read/, `${relPath} ${callExpr}`);
      writeFileSync(join(dir, relPath), origSrc, "utf8");
      git(dir, ["add", relPath]);
    }

    // 3. Removing `or "last_value" not in row` from rollback_readiness_probe.py fails via lint diagnostic
    // directly (not only via probe unit tests, which are absent in this synthetic repo).
    const guardLine = '                or "last_value" not in row\n';
    assert.ok(probeSrc.includes(guardLine), "expected last_value guard in rollback_readiness_probe.py");
    writeFileSync(join(dir, "scripts", "rollback_readiness_probe.py"), probeSrc.replace(guardLine, ""), "utf8");
    git(dir, ["add", "scripts/rollback_readiness_probe.py"]);
    const guardCommit = gitCommit(dir, "bad: drop last_value guard");
    assert.notEqual(guardCommit.status, 0, "dropping last_value guard must fail commit via lint");
    assert.match(guardCommit.stdout + guardCommit.stderr, /unsafe-json-read/);
    const guardFull = runLint(dir);
    assert.notEqual(guardFull.status, 0, "dropping last_value guard must fail full lint");
    assert.match(guardFull.stdout + guardFull.stderr, /unsafe-json-read/);
    writeFileSync(join(dir, "scripts", "rollback_readiness_probe.py"), probeSrc, "utf8");
    git(dir, ["add", "scripts/rollback_readiness_probe.py"]);

    // 4. Same-column replacement of a baselined key with an unchecked key still fails commit and full lint.
    assert.ok(musicDeploySrc.includes('evidence["account"]'), "expected evidence['account'] in music-deploy.py");
    writeFileSync(
      join(dir, "wrangler", "scripts", "music-deploy.py"),
      musicDeploySrc.replace('evidence["account"]', 'evidence["last_value"]'),
      "utf8",
    );
    git(dir, ["add", "wrangler/scripts/music-deploy.py"]);
    const sameColCommit = gitCommit(dir, "bad: same-column replacement");
    assert.notEqual(sameColCommit.status, 0, "same-column replacement must fail commit");
    assert.match(sameColCommit.stdout + sameColCommit.stderr, /unsafe-json-read/);
    const sameColFull = runLint(dir);
    assert.notEqual(sameColFull.status, 0, "same-column replacement must fail full lint");
    assert.match(sameColFull.stdout + sameColFull.stderr, /unsafe-json-read/);
    writeFileSync(join(dir, "wrangler", "scripts", "music-deploy.py"), musicDeploySrc, "utf8");
    git(dir, ["add", "wrangler/scripts/music-deploy.py"]);

    // 5. Deletion-only .basedpyright/json-reads-baseline.json and scripts/ci/check_json_reads.py fail closed.
    git(dir, ["rm", "--cached", ".basedpyright/json-reads-baseline.json"]);
    const delReadsBase = gitCommit(dir, "bad: delete json-reads baseline");
    assert.notEqual(delReadsBase.status, 0, "deleting json-reads baseline must fail commit");
    assert.match(delReadsBase.stdout + delReadsBase.stderr, /unsafe-json-read/);
    git(dir, ["reset", "--", ".basedpyright/json-reads-baseline.json"]);

    git(dir, ["rm", "--cached", "scripts/ci/check_json_reads.py"]);
    const delChecker = gitCommit(dir, "bad: delete check_json_reads.py");
    assert.notEqual(delChecker.status, 0, "deleting check_json_reads.py must fail commit");
    assert.match(delChecker.stdout + delChecker.stderr, /missing scripts\/ci\/check_json_reads\.py/);
    git(dir, ["reset", "--", "scripts/ci/check_json_reads.py"]);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("forwarding helpers, comprehensions, map/literals/methods, valid guards, stale baselines, immutable baseline.json, and version-stable f-string keys", () => {
  const stagingSrc = readFileSync(join(ROOT, "scripts", "staging_rollout.py"), "utf8");
  const musicGateSrc = readFileSync(join(ROOT, "scripts", "ci", "music_gate.py"), "utf8");
  const sbomSrc = readFileSync(join(ROOT, "scripts", "release-sbom-target.py"), "utf8");
  const cargoCacheSrc = readFileSync(join(ROOT, "scripts", "cargo_cache.py"), "utf8");

  const customPyright = JSON.stringify(
    {
      pythonVersion: "3.11",
      pythonPlatform: "Linux",
      typeCheckingMode: "basic",
      extraPaths: ["scripts", "scripts/ci"],
      reportAny: "error",
      reportUnknownVariableType: "error",
      reportUnknownArgumentType: "error",
      reportUnknownMemberType: "error",
      reportUnnecessaryComparison: "error",
      reportUnreachable: "error",
      baselineFile: ".basedpyright/baseline.json",
      executionEnvironments: [
        {
          root: "scripts/script_intake.py",
          reportAny: "none",
          reportUnknownVariableType: "none",
          reportUnknownArgumentType: "none",
          reportUnknownMemberType: "none",
        },
      ],
    },
    null,
    2,
  );

  const dir = makeSyntheticRepo(
    {
      "scripts/staging_rollout.py": stagingSrc,
      "scripts/ci/music_gate.py": musicGateSrc,
      "scripts/release-sbom-target.py": sbomSrc,
      "scripts/cargo_cache.py": cargoCacheSrc,
      "scripts/baselined_fix.py": "def bad() -> int:\n    return 'not_an_int'\n",
    },
    { includeBaseline: true, customPyright },
  );
  try {
    // 1. Canonical f-string baseline key is quote-style and Python-version independent.
    const baselineJson = JSON.parse(
      readFileSync(join(dir, ".basedpyright", "json-reads-baseline.json"), "utf8"),
    );
    const sbomEntry = baselineJson.entries.find(
      (e) =>
        e.path === "scripts/release-sbom-target.py" &&
        e.scope === "resolve_tag" &&
        e.target.includes('"tags/"'),
    );
    assert.ok(sbomEntry, "expected release-sbom-target.py resolve_tag tags/ entry in baseline");
    assert.equal(
      sbomEntry.target,
      'github_object(f("tags/"+{obj["sha"]}))',
      `expected version-independent canonical f-string target, got ${sbomEntry.target}`,
    );

    // Comment-editing release-sbom-target.py or swapping quote style inside the f-string stays green.
    writeFileSync(join(dir, "scripts", "release-sbom-target.py"), `${sbomSrc}\n# harmless comment\n`, "utf8");
    git(dir, ["add", "scripts/release-sbom-target.py"]);
    const sbomCommentCommit = gitCommit(dir, "valid: comment in release-sbom-target");
    assert.equal(sbomCommentCommit.status, 0, `${sbomCommentCommit.stdout}\n${sbomCommentCommit.stderr}`);
    assert.equal(runLint(dir).status, 0);

    const swappedQuote = sbomSrc.replace('f"tags/{obj[\'sha\']}"', 'f\'tags/{obj["sha"]}\'');
    assert.notEqual(swappedQuote, sbomSrc, "expected f-string with nested single quotes in release-sbom-target.py");
    writeFileSync(join(dir, "scripts", "release-sbom-target.py"), swappedQuote, "utf8");
    git(dir, ["add", "scripts/release-sbom-target.py"]);
    const sbomSwapCommit = gitCommit(dir, "valid: alternate quote style in f-string");
    assert.equal(sbomSwapCommit.status, 0, `${sbomSwapCommit.stdout}\n${sbomSwapCommit.stderr}`);
    writeFileSync(join(dir, "scripts", "release-sbom-target.py"), sbomSrc, "utf8");
    git(dir, ["add", "scripts/release-sbom-target.py"]);
    assert.equal(gitCommit(dir, "restore release-sbom-target").status, 0);

    // 2. staging_rollout.py forwarding helpers (mapping, validate_baseline) and read_records comprehension.
    const stagingCases = [
      [
        "runtime_ready mapping(decode(body))",
        "    report = mapping(decode(body))\n",
        '    report = mapping(decode(body))\n    if isinstance(report, dict) and report["status"] is None:\n        return False\n',
        true,
      ],
      [
        "docker_image mapping(decode(...))",
        '    details = mapping(decode(docker("image", "inspect", matches[0], "--format", format_string)))\n',
        '    details = mapping(decode(docker("image", "inspect", matches[0], "--format", format_string)))\n    if isinstance(details, dict) and details["status"] is None:\n        return ""\n',
        false,
      ],
      [
        "save_forward_mismatch mapping(decode(body))",
        '    try:\n        report = mapping(decode(body))\n    except GateError:\n        report = dict.fromkeys(("build_revision", "build_id", "deploy_id"), None)\n',
        '    try:\n        report = mapping(decode(body))\n    except GateError:\n        report = dict.fromkeys(("build_revision", "build_id", "deploy_id"), None)\n    if isinstance(report, dict) and report["build_revision"] is None:\n        return\n',
        false,
      ],
      [
        "runtime_observation mapping(decode(body))",
        '    failure = gateway_failure(report)\n    if failure:\n        parts.append("gateway_failure=" + failure)\n    return " ".join(parts)\n',
        '    failure = gateway_failure(report)\n    if failure:\n        parts.append("gateway_failure=" + failure)\n    if isinstance(report, dict) and report["status"] is None:\n        return ""\n    return " ".join(parts)\n',
        false,
      ],
      [
        "unconverged_readiness mapping(decode(body))",
        "    try:\n        report = mapping(decode(body))\n    except GateError:\n        report = None\n",
        '    try:\n        report = mapping(decode(body))\n    except GateError:\n        report = None\n    if isinstance(report, dict) and report["status"] is None:\n        return None, None\n',
        false,
      ],
      [
        "read_records [mapping(decode(line)) ...]",
        "def read_records(path):\n    return [mapping(decode(line)) for line in Path(path).read_bytes().splitlines() if line.strip()]\n",
        'def read_records(path):\n    rows = [mapping(decode(line)) for line in Path(path).read_bytes().splitlines() if line.strip()]\n    for row in rows:\n        if isinstance(row, dict) and row["status"] is None:\n            raise GateError("bad")\n    return rows\n',
        true,
      ],
      [
        "receipt validate_baseline(decode(...))",
        "def receipt(args, client=None):\n    baseline = validate_baseline(decode(Path(args.receipt).read_bytes()))\n",
        'def receipt(args, client=None):\n    baseline = validate_baseline(decode(Path(args.receipt).read_bytes()))\n    if isinstance(baseline, dict) and baseline["status"] is None:\n        return\n',
        true,
      ],
      [
        "verify validate_baseline(decode(...))",
        "def verify(args, client):\n    verification_started = time.monotonic()\n    baseline = validate_baseline(decode(Path(args.receipt).read_bytes()))\n",
        'def verify(args, client):\n    verification_started = time.monotonic()\n    baseline = validate_baseline(decode(Path(args.receipt).read_bytes()))\n    if isinstance(baseline, dict) and baseline["status"] is None:\n        return\n',
        false,
      ],
    ];
    for (const [label, anchor, replacement, checkFull] of stagingCases) {
      assert.ok(stagingSrc.includes(anchor), `missing anchor for ${label}`);
      writeFileSync(join(dir, "scripts", "staging_rollout.py"), stagingSrc.replace(anchor, replacement), "utf8");
      git(dir, ["add", "scripts/staging_rollout.py"]);
      const cRes = gitCommit(dir, `bad: staging_rollout ${label}`);
      assert.notEqual(cRes.status, 0, `${label} must fail real commit`);
      assert.match(cRes.stdout + cRes.stderr, /unsafe-json-read/, label);
      if (checkFull) {
        const fRes = runLint(dir);
        assert.notEqual(fRes.status, 0, `${label} must fail full lint`);
        assert.match(fRes.stdout + fRes.stderr, /unsafe-json-read/, label);
      }
    }

    // Valid guarded control in staging_rollout.py runtime_ready passes commit and full lint.
    writeFileSync(
      join(dir, "scripts", "staging_rollout.py"),
      stagingSrc.replace(
        "    report = mapping(decode(body))\n",
        '    report = mapping(decode(body))\n    if isinstance(report, dict) and "status" in report and report["status"] is None:\n        return False\n',
      ),
      "utf8",
    );
    git(dir, ["add", "scripts/staging_rollout.py"]);
    const stagingGood = gitCommit(dir, "valid: guarded staging_rollout runtime_ready");
    assert.equal(stagingGood.status, 0, `${stagingGood.stdout}\n${stagingGood.stderr}`);
    assert.equal(runLint(dir).status, 0);
    writeFileSync(join(dir, "scripts", "staging_rollout.py"), stagingSrc, "utf8");
    git(dir, ["add", "scripts/staging_rollout.py"]);
    assert.equal(gitCommit(dir, "restore staging_rollout").status, 0);

    // 3. music_gate.py:195 list comprehension + map, list/dict literals, dict comprehension, class method param.
    const mgAnchor = "    lines = [decode_json(line) for line in sys.stdin if line.strip()]\n";
    assert.ok(musicGateSrc.includes(mgAnchor), "expected lines comprehension in music_gate.py");
    const mgBadCases = [
      [
        "list comprehension (exact #8065126783 repro)",
        `${mgAnchor}    for line in lines:\n        if isinstance(line, dict) and line["join"] is None:\n            sys.exit(1)\n`,
        true,
      ],
      [
        "map(decode_json, ...)",
        '    lines = list(map(decode_json, (line for line in sys.stdin if line.strip())))\n    for line in lines:\n        if isinstance(line, dict) and line["join"] is None:\n            sys.exit(1)\n',
        false,
      ],
      [
        "list literal",
        `${mgAnchor}    for item in [decode_json("{}")]:\n        if isinstance(item, dict) and item["join"] is None:\n            sys.exit(1)\n`,
        false,
      ],
      [
        "dict literal",
        `${mgAnchor}    bag = {"a": decode_json("{}")}\n    if isinstance(bag["a"], dict) and bag["a"]["join"] is None:\n        sys.exit(1)\n`,
        false,
      ],
      [
        "dict comprehension",
        `${mgAnchor}    by_i = {i: decode_json("{}") for i in range(1)}\n    for v in by_i.values():\n        if isinstance(v, dict) and v["join"] is None:\n            sys.exit(1)\n`,
        false,
      ],
      [
        "class method parameter",
        `${mgAnchor}    class Helper:\n        def read(self, row: object) -> bool:\n            return isinstance(row, dict) and row["join"] is None\n    if Helper().read(decode_json("{}")):\n        sys.exit(1)\n`,
        false,
      ],
    ];
    for (const [label, replacement, checkFull] of mgBadCases) {
      writeFileSync(join(dir, "scripts", "ci", "music_gate.py"), musicGateSrc.replace(mgAnchor, replacement), "utf8");
      git(dir, ["add", "scripts/ci/music_gate.py"]);
      const cRes = gitCommit(dir, `bad: music_gate ${label}`);
      assert.notEqual(cRes.status, 0, `music_gate ${label} must fail commit`);
      assert.match(cRes.stdout + cRes.stderr, /unsafe-json-read/, label);
      if (checkFull) {
        const fRes = runLint(dir);
        assert.notEqual(fRes.status, 0, `music_gate ${label} must fail full lint`);
        assert.match(fRes.stdout + fRes.stderr, /unsafe-json-read/, label);
      }
    }

    // 4. Valid guard styles accepted in exempt scripts without false positives.
    const validCommitGuardCases = [
      [
        "focused try/except KeyError",
        `${mgAnchor}    for row in lines:\n        if isinstance(row, dict):\n            try:\n                if row["join"] is None:\n                    sys.exit(1)\n            except KeyError:\n                pass\n`,
      ],
      [
        "row.keys() >= set",
        `${mgAnchor}    for row in lines:\n        if isinstance(row, dict) and row.keys() >= {"join"} and row["join"] is None:\n            sys.exit(1)\n`,
      ],
      [
        "key in row.keys()",
        `${mgAnchor}    for row in lines:\n        if isinstance(row, dict) and "join" in row.keys() and row["join"] is None:\n            sys.exit(1)\n`,
      ],
      [
        "any(k not in row for k in ...)",
        `${mgAnchor}    for row in lines:\n        if isinstance(row, dict):\n            if any(k not in row for k in ("join", "play")):\n                continue\n            if row["join"] is None:\n                sys.exit(1)\n`,
      ],
    ];
    for (const [label, replacement] of validCommitGuardCases) {
      writeFileSync(join(dir, "scripts", "ci", "music_gate.py"), musicGateSrc.replace(mgAnchor, replacement), "utf8");
      git(dir, ["add", "scripts/ci/music_gate.py"]);
      const cRes = gitCommit(dir, `valid guard: ${label}`);
      assert.equal(cRes.status, 0, `${label} must pass commit: ${cRes.stdout}\n${cRes.stderr}`);
    }
    // Guards whose argument/member types basedpyright flags on dict[Unknown, Unknown] still produce zero check_json_reads findings.
    const validCheckerGuardCases = [
      [
        "set.issubset(row)",
        `${mgAnchor}    for row in lines:\n        if isinstance(row, dict) and {"join"}.issubset(row) and row["join"] is None:\n            sys.exit(1)\n`,
      ],
      [
        "truthy row.get(key)",
        `${mgAnchor}    for row in lines:\n        if isinstance(row, dict) and row.get("join") and row["join"] == 1:\n            sys.exit(1)\n`,
      ],
      [
        "flipped None is not row.get(key)",
        `${mgAnchor}    for row in lines:\n        if isinstance(row, dict) and None is not row.get("join") and row["join"] == 1:\n            sys.exit(1)\n`,
      ],
      [
        "for k, v in row.items()",
        `${mgAnchor}    for row in lines:\n        if isinstance(row, dict):\n            for k, _v in row.items():\n                if row[k] is None:\n                    sys.exit(1)\n`,
      ],
    ];
    for (const [label, replacement] of validCheckerGuardCases) {
      writeFileSync(join(dir, "scripts", "ci", "music_gate.py"), musicGateSrc.replace(mgAnchor, replacement), "utf8");
      const jRes = spawnSync(
        "python3",
        ["-I", "-B", "scripts/ci/check_json_reads.py", "scripts/ci/music_gate.py"],
        { cwd: dir, env: fixtureGitEnv(), encoding: "utf8" },
      );
      assert.equal(jRes.status, 0, `${label} must pass check_json_reads: ${jRes.stdout}\n${jRes.stderr}`);
    }
    writeFileSync(join(dir, "scripts", "ci", "music_gate.py"), musicGateSrc, "utf8");
    git(dir, ["add", "scripts/ci/music_gate.py"]);
    assert.equal(gitCommit(dir, "restore music_gate").status, 0);

    // Broad try/except wrapping a decoder call in cargo_cache.py still refuses new unchecked reads.
    const ccAnchor = "            inventory = json.loads(args.inventory.read_text())\n";
    assert.ok(cargoCacheSrc.includes(ccAnchor), "expected inventory = json.loads(...) in cargo_cache.py");
    writeFileSync(
      join(dir, "scripts", "cargo_cache.py"),
      cargoCacheSrc.replace(
        ccAnchor,
        `${ccAnchor}            if isinstance(inventory, dict) and inventory["probe_missing"] is None:\n                return 1\n`,
      ),
      "utf8",
    );
    git(dir, ["add", "scripts/cargo_cache.py"]);
    const ccBad = gitCommit(dir, "bad: broad try in cargo_cache");
    assert.notEqual(ccBad.status, 0, "broad try wrapping decoder must still refuse new unchecked reads");
    assert.match(ccBad.stdout + ccBad.stderr, /unsafe-json-read/);
    writeFileSync(join(dir, "scripts", "cargo_cache.py"), cargoCacheSrc, "utf8");
    git(dir, ["add", "scripts/cargo_cache.py"]);

    // 5. Stale json-reads baseline entries fail both real commit and full lint.
    const staleAnchor = '    version = deploy_version(read_records(args.output), baseline["started"])\n';
    assert.ok(stagingSrc.includes(staleAnchor), "expected baseline['started'] in staging_rollout.py");
    writeFileSync(
      join(dir, "scripts", "staging_rollout.py"),
      stagingSrc.replace(
        staleAnchor,
        `    if "started" not in baseline:\n        raise GateError("missing_started")\n${staleAnchor}`,
      ),
      "utf8",
    );
    git(dir, ["add", "scripts/staging_rollout.py"]);
    const staleCommit = gitCommit(dir, "bad: stale json-reads baseline");
    assert.notEqual(staleCommit.status, 0, "fixing a baselined read without shrinking baseline must fail commit");
    assert.match(staleCommit.stdout + staleCommit.stderr, /stale-json-read-baseline/);
    const staleFull = runLint(dir);
    assert.notEqual(staleFull.status, 0, "fixing a baselined read without shrinking baseline must fail full lint");
    assert.match(staleFull.stdout + staleFull.stderr, /stale-json-read-baseline/);
    writeFileSync(join(dir, "scripts", "staging_rollout.py"), stagingSrc, "utf8");
    git(dir, ["add", "scripts/staging_rollout.py"]);

    // 6. Local full lint (CI unset) never rewrites .basedpyright/baseline.json when a baselined
    // type error is fixed, while CI=true refuses the outdated type baseline (exit 3).
    const baselinePath = join(dir, ".basedpyright", "baseline.json");
    const baselineBefore = readFileSync(baselinePath, "utf8");
    assert.ok(baselineBefore.includes("baselined_fix.py"), "expected baselined_fix.py in baseline.json");
    writeFileSync(join(dir, "scripts", "baselined_fix.py"), "def bad() -> int:\n    return 1\n", "utf8");

    const localEnv = fixtureGitEnv();
    delete localEnv.CI;
    delete localEnv.GITHUB_ACTIONS;
    const localFull = runLint(dir, [], localEnv);
    assert.equal(
      localFull.status,
      0,
      `local full lint failed after fixing type error: ${localFull.stdout}\n${localFull.stderr}`,
    );
    assert.equal(
      readFileSync(baselinePath, "utf8"),
      baselineBefore,
      "local lint-python.sh must not mutate .basedpyright/baseline.json",
    );

    const ciEnv = fixtureGitEnv({ CI: "true" });
    delete ciEnv.GITHUB_ACTIONS;
    const ciFull = runLint(dir, [], ciEnv);
    assert.equal(
      ciFull.status,
      3,
      `CI full lint must exit 3 on outdated type baseline: ${ciFull.stdout}\n${ciFull.stderr}`,
    );
    assert.match(ciFull.stdout + ciFull.stderr, /baselined errors changed|--baselinemode=lock/);
    assert.equal(
      readFileSync(baselinePath, "utf8"),
      baselineBefore,
      "CI lint-python.sh must not mutate .basedpyright/baseline.json",
    );
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
