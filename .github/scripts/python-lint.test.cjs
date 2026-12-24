const assert = require("node:assert/strict");
const { execFileSync, spawnSync } = require("node:child_process");
const {
  chmodSync,
  copyFileSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} = require("node:fs");
const { tmpdir } = require("node:os");
const { join, resolve } = require("node:path");
const { test } = require("node:test");

const ROOT = resolve(__dirname, "../..");
const SCRIPT = join(ROOT, "scripts", "lint-python.sh");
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

function runLint(cwd, args = []) {
  return spawnSync("bash", ["scripts/lint-python.sh", ...args], {
    cwd,
    encoding: "utf8",
  });
}

function git(cwd, args) {
  return execFileSync("git", args, { cwd, encoding: "utf8" }).trim();
}

function gitCommit(cwd, message) {
  return spawnSync("git", ["commit", "-m", message], {
    cwd,
    encoding: "utf8",
  });
}

function makeSyntheticRepo(files, { includeBaseline = false, customPyright = null } = {}) {
  const dir = mkdtempSync(join(tmpdir(), "two-bot-py-lint-test-"));
  git(dir, ["init", "-q", "-b", "main"]);
  git(dir, ["config", "user.email", "test@example.com"]);
  git(dir, ["config", "user.name", "Test"]);
  git(dir, ["config", "commit.gpgsign", "false"]);
  mkdirSync(join(dir, "scripts"), { recursive: true });
  mkdirSync(join(dir, ".githooks"), { recursive: true });
  copyFileSync(SCRIPT, join(dir, "scripts", "lint-python.sh"));
  copyFileSync(RUFF_TOML, join(dir, "ruff.toml"));
  writeFileSync(join(dir, "pyrightconfig.json"), `${customPyright || SYNTHETIC_PYRIGHT}\n`, "utf8");
  copyFileSync(SCRIPT_INTAKE, join(dir, "scripts", "script_intake.py"));
  const hook = join(dir, ".githooks", "pre-commit");
  writeFileSync(
    hook,
    "#!/usr/bin/env bash\nset -euo pipefail\nexec bash scripts/lint-python.sh --staged\n",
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
    decode_json,
    expect_list,
    expect_object,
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
    for item in expect_list(decode_json(raw), label="sequences"):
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

const UNSAFE_LOOP_DECODED_LIST = `from script_intake import decode_json, expect_list


def read_values(raw: str) -> list[object]:
    out: list[object] = []
    for row in expect_list(decode_json(raw), label="rows"):
        out.append(row["last_value"])
    return out
`;

const UNSAFE_LOOP_EXPECT_OBJECT = `from script_intake import decode_json, expect_list, expect_object


def read_values(raw: str) -> list[object]:
    out: list[object] = []
    for item in expect_list(decode_json(raw), label="rows"):
        row = expect_object(item, label="row")
        out.append(row["last_value"])
    return out
`;

const UNSAFE_DICT_CHECK_LOOKUP = `from script_intake import decode_json


def read_value(raw: str) -> object:
    row = decode_json(raw)
    if isinstance(row, dict):
        return row["last_value"]
    return None
`;

const UNSAFE_LOOP_DICT_CHECK = `from script_intake import decode_json


def read_values(raw: str) -> list[object]:
    rows = decode_json(raw)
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
  const res = runLint(ROOT);
  assert.equal(res.status, 0, `${res.stdout}\n${res.stderr}`);
});

test("real git commit and full lint refuse unsafe JSON lookups while valid controls pass under 3 seconds", () => {
  const dir = makeSyntheticRepo({ "scripts/probe.py": VALID_PROBE });
  try {
    const cases = [
      ["json.loads subscript", UNSAFE_JSON_LOADS, /TID251|reportAny/],
      ["json.load nested subscript", UNSAFE_JSON_LOAD, /TID251|reportAny/],
      ["loop over decoded list subscript", UNSAFE_LOOP_DECODED_LIST, /reportIndexIssue/],
      ["loop over expect_object subscript", UNSAFE_LOOP_EXPECT_OBJECT, /reportIndexIssue/],
      ["dict check then unchecked lookup", UNSAFE_DICT_CHECK_LOOKUP, /reportUnknownVariableType/],
      ["loop with list+dict check then lookup", UNSAFE_LOOP_DICT_CHECK, /reportUnknown/],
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
    writeFileSync(join(dir, "scripts", "probe.py"), UNSAFE_LOOP_DICT_CHECK, "utf8");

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
