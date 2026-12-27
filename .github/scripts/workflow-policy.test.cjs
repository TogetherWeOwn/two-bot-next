const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const { mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } = require("node:fs");
const { tmpdir } = require("node:os");
const { join } = require("node:path");
const { test } = require("node:test");

const dir = join(__dirname, "..", "workflows");
const workflows = readdirSync(dir)
  .filter((f) => /\.ya?ml$/.test(f))
  .map((f) => ({
    file: f,
    text: readFileSync(join(dir, f), "utf8").replace(/^\s*#.*\n/gm, ""),
  }));

function jobs(text) {
  const body = text.split(/^jobs:\n/m)[1] ?? "";
  const found = {};
  for (const block of body.split(/^(?=  [\w-]+:\n)/m)) {
    const name = /^  ([\w-]+):\n/.exec(block)?.[1];
    if (name) found[name] = block;
  }
  return found;
}

const workflow = (file) => workflows.find((w) => w.file === file).text;
const header = (block) => block.split(/^ {4}steps:\n/m)[0];
const steps = (block) => block.split(/^ {6}- /m).slice(1);
const canWrite = (block) =>
  /contents: write|write-all|create-github-app-token|packages: write/.test(block);
const runsProjectCode = (block) =>
  /setup-ci-deps|setup-vp@|\b(?:vp|pnpm|npm|npx|yarn|bun|cargo|uv|pip|poetry|go|make) (?:install|i|ci|run|build|test|exec|sync|get|generate)\b/.test(
    block,
  );

for (const { file, text } of workflows) {
  test(`${file}: third-party actions are pinned to a full commit SHA`, () => {
    for (const m of text.matchAll(/^\s*-?\s*uses:\s*([^\s#]+)/gm)) {
      const ref = m[1];
      // ./ and $/ are actions in this repository; $/ reads them at the workflow's own commit.
      if (ref.startsWith("./") || ref.startsWith("$/") || ref.startsWith("docker://")) continue;
      assert.match(ref, /@[0-9a-f]{40}$/, `${ref} is not pinned to a commit SHA`);
    }
  });

  test(`${file}: permissions are declared, at the top or on every job`, () => {
    if (/^permissions:/m.test(text)) return;
    for (const [name, block] of Object.entries(jobs(text))) {
      assert.match(header(block), /^ {4}permissions:/m, `${name} has no permissions block`);
    }
  });

  test(`${file}: secrets reach steps, never the whole workflow or job`, () => {
    const top = text.split(/^jobs:\n/m)[0];
    assert.doesNotMatch(top, /secrets\./, "workflow-level env holds a secret");
    for (const [name, block] of Object.entries(jobs(text))) {
      if (/^ {4}uses: /m.test(block)) continue;
      const env = /^ {4}env:\n((?: {6}.*\n)*)/m.exec(header(block))?.[1] ?? "";
      assert.doesNotMatch(env, /secrets\./, `${name} puts a secret in job-level env`);
    }
  });

  test(`${file}: no job both holds a write token and installs or runs project code`, () => {
    for (const [name, block] of Object.entries(jobs(text))) {
      if (/^ {4}uses: /m.test(block)) continue;
      assert.ok(!(canWrite(block) && runsProjectCode(block)), `${name} can write and runs code`);
    }
  });

  test(`${file}: a job in a container runs its steps with bash`, () => {
    for (const [name, block] of Object.entries(jobs(text))) {
      if (!/^ {4}container:/m.test(header(block))) continue;
      assert.match(
        header(block),
        /^ {4}defaults:\n {6}run:\n {8}shell: bash$/m,
        `${name} runs its steps with sh, which has no pipefail or $SECONDS; set \`defaults.run.shell: bash\` on the job`,
      );
    }
  });

  test(`${file}: a command piped into tee still fails its step`, () => {
    const keepsFailure = /^\s*shell: bash\s*$|\bset -[a-z]*o pipefail\b/m;
    const top = text.split(/^jobs:\n/m)[0];
    for (const [name, block] of Object.entries(jobs(text))) {
      for (const step of steps(block)) {
        if (!/\|&?\s*tee\b/.test(step)) continue;
        assert.ok(
          [top, header(block), step].some((part) => keepsFailure.test(part)),
          `${name} pipes into tee without pipefail, so a failed command passes; add \`shell: bash\` to the step`,
        );
      }
    }
  });

  if (/^\s*pull_request_target:/m.test(text)) {
    test(`${file}: pull_request_target never checks out the pull request's code`, () => {
      assert.doesNotMatch(
        text,
        /ref:\s*\$\{\{\s*github\.event\.pull_request\.head\.(?:sha|ref)/,
        "pull_request_target runs with secrets; checking out the PR head runs untrusted code with them",
      );
    });
  }
}

// The names under `on:`, in any of the forms that GitHub accepts. An inline mapping also returns its inner keys.
function triggers(text) {
  const [, inline, block] = /^["']?on["']?:(.*)\n((?:(?: .*)?\n)*)/m.exec(text);
  const names = inline.replace(/#.*/, "").match(/\w+/g);
  if (names) return names;
  const indent = /^ +/.exec(block)[0];
  return [...block.matchAll(new RegExp(`^${indent}(?:- *)?["']?(\\w+)`, "gm"))].map((m) => m[1]);
}

// A job reaches production through the environment that holds its credentials, or by starting a workflow that does.
const reachesProduction = (text) =>
  Object.values(jobs(text)).some((block) =>
    /production|\$\{\{/i.test(/^ {4}environment:(.*\n(?: {6}.*\n)*)/m.exec(block)?.[1] ?? ""),
  ) || /(?:workflow run|workflows\/|workflow_id:) *["']?deploy-[\w-]*production/.test(text);

test("only a manual run starts a workflow that can reach production", () => {
  const reaching = workflows.filter(({ text }) => reachesProduction(text));
  assert.ok(reaching.some(({ file }) => file === "deploy-production.yml"), "deploy-production.yml is not recognized");
  for (const { file, text } of reaching) {
    assert.deepEqual(triggers(text), ["workflow_dispatch"], `${file} can reach production without a manual run`);
  }
});

test("the manual-run rule sees an automatic trigger in every form", () => {
  for (const on of [
    "on:\n  push:\n    branches:\n      - main\n  workflow_dispatch:\n",
    "on:\n  workflow_dispatch:\n  schedule:\n    - cron: \"17 9 * * *\"\n",
    "on:\n  workflow_run: # after CI\n    workflows: [CI]\n",
    "on:\n  - workflow_dispatch\n  - push\n",
    "on: [push, workflow_dispatch]\n",
    "on: push\n",
    "on: { push: { branches: [main] } }\n",
  ]) {
    assert.notDeepEqual(triggers(`name: x\n\n${on}\njobs:\n`), ["workflow_dispatch"], on);
  }
  assert.deepEqual(triggers("on:\n  workflow_dispatch:\n    inputs:\n      push:\n        type: string\n\njobs:\n"), [
    "workflow_dispatch",
  ]);
});

test("a release stops unless its commit is the head of main with a passed Check", (t) => {
  const bin = mkdtempSync(join(tmpdir(), "release-gate-"));
  t.after(() => rmSync(bin, { recursive: true }));
  writeFileSync(
    join(bin, "gh"),
    '#!/usr/bin/env bash\ncase $2 in\n  */commits/main) cat "$MAIN" ;;\n  */check-runs\\?check_name=Check*) echo "$CHECKS"; [[ -z $NEXT ]] || echo "$NEXT" > "$MAIN" ;;\n  *) exit 1 ;;\nesac\n',
    { mode: 0o755 },
  );
  const sha = "a".repeat(40);
  // `next` is where main moves to while the gate reads the Check.
  const gateWhile = (next, main, ...check_runs) => {
    writeFileSync(join(bin, "main"), main && JSON.stringify({ sha: main }));
    return spawnSync("bash", [join(__dirname, "release-gate.sh")], {
      encoding: "utf8",
      env: {
        PATH: `${bin}:${process.env.PATH}`,
        GITHUB_REPOSITORY: "o/r",
        GITHUB_SHA: sha,
        MAIN: join(bin, "main"),
        NEXT: next && JSON.stringify({ sha: next }),
        CHECKS: JSON.stringify({ check_runs }),
      },
    });
  };
  const gate = (...answers) => gateWhile("", ...answers);
  const passed = { status: "completed", conclusion: "success" };
  assert.equal(gate(sha, passed).status, 0);
  const moved = gate("b".repeat(40), passed);
  assert.equal(moved.status, 1);
  assert.match(moved.stdout, /main is at b{40}/);
  assert.equal(gateWhile("b".repeat(40), sha, passed).status, 1, "main moved while the gate read the Check");
  for (const [name, stopped] of Object.entries({
    failed: gate(sha, { status: "completed", conclusion: "failure" }),
    "still running": gate(sha, { status: "in_progress", conclusion: null }),
    "one of two failed": gate(sha, passed, { status: "completed", conclusion: "failure" }),
    missing: gate(sha),
    "unreadable main": gate("", passed),
  })) {
    assert.notEqual(stopped.status, 0, `a release starts with a Check that is ${name}`);
  }
});

// The gate counts only as a step of its own that always runs and whose failure stops the job.
// `changes` checks the commit before the migrations, and every other job waits for it. A merge in between must not leave
// migrations without their code, so `deploy` checks again only in a rerun, which can come much later.
const gated = ["changes", "deploy"];

function ungatedJobs(text) {
  return gated.filter((name) => {
    const block = jobs(text)[name];
    const gateStep = (step) => {
      const always = name === "deploy" ? step.replace("        if: needs.changes.outputs.attempt != github.run_attempt\n", "") : step;
      return /^ {8}run: bash \.github\/scripts\/release-gate\.sh$/m.test(always) && !/^(?: {8})?(?:if|continue-on-error):/m.test(always);
    };
    const all = steps(block);
    const secret = all.findIndex((step) => /secrets\./.test(step));
    const gate = all.findIndex(gateStep);
    return /^ {4}continue-on-error:/m.test(header(block)) || gate < 0 || (secret >= 0 && gate >= secret);
  });
}

test("deploy checks the commit again only when `changes` checked it in an earlier attempt", (t) => {
  const all = jobs(workflow("deploy-production.yml"));
  const output = join(mkdtempSync(join(tmpdir(), "attempt-")), "output");
  t.after(() => rmSync(join(output, ".."), { recursive: true }));
  // A rerun of failed jobs keeps the outputs of `changes`; a full rerun checks the commit again and records its own attempt.
  const recorded = (attempt) => {
    const step = steps(all["changes"]).find((text) => /^(?: {8})?id: detect$/m.test(text));
    const script = /^ {8}run: (.*\n(?: {10}.*\n)*)/m.exec(step)[1].split("\n").find((line) => line.includes("attempt="));
    if (!script) return "";
    writeFileSync(output, "");
    assert.equal(spawnSync("bash", ["-c", script], { env: { ...process.env, GITHUB_RUN_ATTEMPT: attempt, GITHUB_OUTPUT: output } }).status, 0);
    return readFileSync(output, "utf8").trim().replace("attempt=", "");
  };
  assert.match(header(all["changes"]), /^ {6}attempt: \$\{\{ steps\.detect\.outputs\.attempt \}\}$/m);
  for (const name of ["deploy"]) {
    const step = steps(all[name]).find((text) => text.includes("release-gate.sh"));
    const condition = /^ {8}if: (\S+) != (\S+)$/m.exec(step).slice(1);
    const checks = (earlier, now) => {
      const values = { "needs.changes.outputs.attempt": earlier, "github.run_attempt": now };
      const [left, right] = condition.map((side) => values[side] ?? side.replaceAll("'", ""));
      return left !== right;
    };
    assert.equal(checks(recorded("1"), "1"), false, `${name} stops halfway through a first run`);
    assert.equal(checks(recorded("2"), "2"), false, `${name} stops halfway through a full rerun`);
    assert.equal(checks(recorded("1"), "2"), true, `${name} reruns alone without a check`);
    assert.equal(checks("", "1"), true, `${name} runs without a check when no attempt was recorded`);
  }
});

test("a production deploy checks its commit before it migrates and before it reads a secret", () => {
  const text = workflow("deploy-production.yml");
  assert.deepEqual(ungatedJobs(text), []);
  const run = "        run: bash .github/scripts/release-gate.sh\n";
  for (const broken of [
    "",
    `        if: false\n${run}`,
    `        continue-on-error: true\n${run}`,
    `${run}        env:\n          TOKEN: \${{ secrets.TOKEN }}\n`,
  ]) {
    assert.deepEqual(ungatedJobs(text.replaceAll(run, broken)), gated, broken || "the gate removed");
  }
  const all = jobs(text);
  const waitsForChanges = (name) =>
    name === "changes" ||
    /^ {4}needs: \[?([\w, ]+)/m.exec(all[name])?.[1].split(/, */).some((need) => waitsForChanges(need.trim())) === true;
  assert.deepEqual(Object.keys(all).filter((name) => !waitsForChanges(name)), [], "a job runs before the commit is checked");
});

test("every job that checks out code does not keep the token unless it pushes", () => {
  for (const { file, text } of workflows) {
    for (const [name, block] of Object.entries(jobs(text))) {
      for (const step of steps(block)) {
        if (!/uses: actions\/checkout@/.test(step)) continue;
        if (/persist-credentials: true/.test(step)) {
          assert.ok(canWrite(block), `${file} ${name} keeps checkout credentials but never writes`);
        }
      }
    }
  }
});
