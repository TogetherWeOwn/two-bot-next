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
// A shell other than bash can skip a script and still succeed.
const otherShell = (text) => /^ *["']?shell["']?\s*:(?! *bash *$)/m.test(text);
const header = (block) => block.split(/^ {4}steps:\n/m)[0];
const steps = (block) => block.split(/^ {6}- /m).slice(1);
const canWrite = (block) =>
  /contents: write|write-all|create-github-app-token|packages: write/.test(block);
const runsProjectCode = (block) =>
  /setup-ci-deps|setup-vp@|\b(?:vp|pnpm|npm|npx|yarn|bun|cargo|uv|pip|poetry|go|make) (?:install|i|ci|run|build|test|exec|sync|get|generate)\b/.test(
    block,
  );

// A secret that an expression reads. The word alone is text.
const readsSecret = /\$\{\{[^}]*\bsecrets\b/i;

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
  const flow = inline.replace(/#.*/, "").trim();
  if (flow) return `${flow}\n${block.replace(/#.*/g, "")}`.match(/\w+/g) ?? [];
  const indent = /^ +/.exec(block)[0];
  return [...block.matchAll(new RegExp(`^${indent}(?:- *)?["']?(\\w+)`, "gm"))].map((m) => m[1]);
}

// A job reaches production through the environment that holds its credentials, or by starting a workflow that does.
// A workflow that names a production deploy counts, however it would start one. A message about it does not.
const reachesProduction = (text) =>
  Object.values(jobs(text)).some((block) =>
    /production|\$\{\{/i.test(/^ {4}environment:(.*\n(?: {6}.*\n)*)/m.exec(block)?.[1] ?? ""),
  ) || /deploy(?:-[\w-]*| )production/i.test(text.replace(/^name:.*$|^ *#.*$|^ *echo "(?:[^"$`]|\$\{?\w)*"(?: >&2)?$/gm, ""));

test("only a manual run starts a workflow that can reach production", () => {
  const reaching = workflows.filter(({ text }) => reachesProduction(text));
  assert.ok(reaching.some(({ file }) => file === "deploy-production.yml"), "deploy-production.yml is not recognized");
  for (const { file, text } of reaching) {
    assert.deepEqual(triggers(text), ["workflow_dispatch"], `${file} can reach production without a manual run`);
  }
});

const productionTag = "refs/tags/production-20261228-180000";
const ownIf = (block) =>
  (/^ {4}if:(.*\n(?: {6,}.*\n)*)/m.exec(header(block))?.[1] ?? "true").replace(/^\s*[>|]-?\s*\n/, "").replace(/\$\{\{|\}\}/g, "").trim();
const needed = (block) => {
  const [, inline, list] = /^ {4}needs:(.*)\n((?: {6}- .*\n)*)/m.exec(header(block)) ?? [null, "", ""];
  return `${inline}\n${list}`.match(/[\w-]+(?=[\s,\]]|$)/g)?.filter((name) => name !== "-") ?? [];
};
// Whether a job can start on `ref` for some result of the jobs it needs. A job that needs a skipped one is skipped too,
// unless its own condition asks for the state of the run.
function canStart(all, name, ref, inputs = {}) {
  const condition = ownIf(all[name]);
  const needs = needed(all[name]);
  const asks = /\b(?:always|cancelled|failure|success)\(\)/.test(condition);
  if (!asks && !needs.every((need) => canStart(all, need, ref, inputs))) return false;
  const evaluate = new Function("github", "inputs", "needs", "startsWith", "always", "cancelled", "failure", `return (${condition})`);
  const repository = { repository: "TogetherWeOwn/two-bot-next", repository_id: "1396224242" };
  const github = { ...repository, ref, ref_protected: true, run_attempt: 1, event_name: "workflow_dispatch" };
  return ["success", "failure"].some((result) =>
    evaluate(
      github,
      inputs,
      Object.fromEntries(needs.map((need) => [need, { result, outputs: { pending: "true", attempt: 1 } }])),
      (value, prefix) => value.startsWith(prefix),
      () => true,
      () => false,
      () => result === "failure",
    ),
  );
}
const environmentName = (block) => {
  const [, inline, nested] = /^ {4}environment:(.*)\n((?: {6}.*\n)*)/m.exec(block) ?? [null, "", ""];
  return (/\bname: *(\$\{\{.*?\}\}[\w-]*|[\w-]+)/.exec(inline || nested)?.[1] ?? inline).trim();
};
// An expression can be `production`. The history backfill deploys nothing, and its own environment asks a reviewer.
const productionJobs = (all) =>
  all.flatMap(({ file, text }) =>
    Object.entries(jobs(text))
      .filter(([, block]) => /production|\$\{\{/i.test(environmentName(block)) && environmentName(block) !== "production-backfill")
      .map(([name]) => ({ file, name, all: jobs(text) })),
  );

test("a job gets a production environment only on a production- tag", () => {
  for (const [environment, count] of [
    [" production", 1],
    ["\n      name: production-migrate-plan", 1],
    [" {name: production, deployment: false}", 1],
    ["\n      url: https://example.com\n      name: ${{ inputs.target }}-migrate-plan", 1],
    [" ${{ inputs.target }}", 1],
    [" staging", 0],
    ["\n      name: staging\n      url: ${{ steps.x.outputs.url }}", 0],
  ]) {
    const text = `on: workflow_dispatch\njobs:\n  new:\n    environment:${environment}\n    steps:\n      - run: true\n`;
    const found = productionJobs([{ file: "new.yml", text }]);
    assert.equal(found.length, count, environment);
    for (const { all, name } of found) assert.equal(canStart(all, name, "refs/heads/main"), true, "a job without a condition passes");
  }
  const found = productionJobs(workflows);
  assert.deepEqual(found.map(({ file, name }) => `${file} ${name}`).sort(), [
    "deletion-status.yml read",
    "deploy-music-production.yml production",
    "deploy-production.yml deploy",
    "deploy-production.yml live_check",
    "deploy-production.yml migrate_apply",
    "deploy-production.yml migrate_plan",
    "deploy-production.yml rollback",
    "production-metrics-readback.yml readback",
    "production-ownership-status.yml status",
  ]);
  const actions = /^ {8}options: \[(release.+)\]$/m.exec(workflow("deploy-music-production.yml"))[1].split(", ");
  for (const { file, name, all } of found) {
    const inputs = file === "deploy-music-production.yml" ? actions.map((action) => ({ action })) : [{ target: "production" }];
    assert.ok(inputs.some((input) => canStart(all, name, productionTag, input)), `${file} ${name} refuses the tag`);
    for (const ref of ["refs/heads/main", "refs/heads/production-x", "refs/tags/main", "refs/tags/v2026.1228.0", "refs/tags/preproduction-1"]) {
      for (const input of inputs) assert.equal(canStart(all, name, ref, input), false, `${file} ${name} gets production on ${ref}`);
    }
  }
  const counts = jobs(workflow("deletion-status.yml"));
  assert.equal(canStart(counts, "read", "refs/heads/main", { target: "staging" }), true, "staging counts need main");
  assert.equal(canStart(counts, "read", productionTag, { target: "staging" }), false, "staging counts start on a tag");
});

test("the manual-run rule sees every way to name a production deploy", () => {
  for (const command of [
    "gh workflow run deploy-production.yml --ref main",
    "gh workflow run \\\n            deploy-production.yml",
    "gh workflow run --ref main deploy-production.yml",
    "gh workflow run -R o/r 'Deploy production'",
    "gh api -X POST repos/o/r/actions/workflows/deploy-production.yml/dispatches",
    'echo "$(gh workflow run --ref main deploy-production.yml)"',
  ]) {
    assert.equal(reachesProduction(`on: push\njobs:\n  a:\n    steps:\n      - run: |\n            ${command}\n`), true, command);
  }
  assert.equal(reachesProduction('on: push\njobs:\n  a:\n    steps:\n      # deploy-production.yml\n      - run: |\n          echo "Start deploy-production.yml."\n'), false);
});

test("no automatic workflow has a token that can start another workflow", () => {
  const starts = (text) => /actions["']?: *["']?write|write-all/.test(text) || !/^permissions:/m.test(text);
  // Closes issues without an answer; it needs the permission for its own saved state.
  const allowed = ["stale-needs-more-info.yml"];
  const found = workflows.filter(({ file, text }) => starts(text) && triggers(text).some((name) => name !== "workflow_dispatch") && !allowed.includes(file));
  assert.deepEqual(found.map(({ file }) => file), []);
});

test("the manual-run rule sees an automatic trigger in every form", () => {
  for (const on of [
    "on:\n  push:\n    branches:\n      - main\n  workflow_dispatch:\n",
    "on:\n  workflow_dispatch:\n  schedule:\n    - cron: \"17 9 * * *\"\n",
    "on:\n  workflow_run: # after CI\n    workflows: [CI]\n",
    "on:\n  - workflow_dispatch\n  - push\n",
    "on: [push, workflow_dispatch]\n",
    "on: [workflow_dispatch,\n  push]\n",
    "on: [\n  workflow_dispatch, push]\n",
    "on: push\n",
    "on: { push: { branches: [main] } }\n",
  ]) {
    assert.notDeepEqual(triggers(`name: x\n\n${on}\njobs:\n`), ["workflow_dispatch"], on);
  }
  assert.deepEqual(triggers("on:\n  workflow_dispatch:\n    inputs:\n      push:\n        type: string\n\njobs:\n"), [
    "workflow_dispatch",
  ]);
});

test("a run that stops before it deploys leaves the production status of its commit alone", () => {
  const publish = jobs(workflow("deploy-production.yml"));
  const step = steps(publish["deploy"]).find((text) => text.includes("createCommitStatus"));
  assert.match(step, /^ {8}if: .*always\(\).*steps\.deploy\.outcome != '' && steps\.deploy\.outcome != 'skipped'/m);
  assert.ok(steps(publish["deploy"]).some((text) => /^(?: {8})?id: deploy$/m.test(text)));
});

test("a rerun of only a failed migration job stops before it migrates", () => {
  const all = jobs(workflow("deploy-production.yml"));
  for (const name of ["migrate_plan", "live_check", "migrate_apply"]) {
    assert.match(header(all[name]), /^ {4}needs: (?:changes|\[changes, .*\])$/m, name);
    const [first] = steps(all[name]);
    assert.match(first, /^ {8}if: needs\.changes\.outputs\.attempt != github\.run_attempt$/m, name);
    const script = /^ {8}run: \|\n((?: {10}.*\n)+)/m.exec(first)[1];
    assert.equal(spawnSync("bash", ["-e", "-c", script]).status, 1, name);
  }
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
      return /^ {8}run: bash \.github\/scripts\/release-gate\.sh$/m.test(always) && !otherShell(always) && !/^(?: {8})?["']?(?:if|continue-on-error)["']?\s*:/m.test(always);
    };
    const all = steps(block);
    const secret = all.findIndex((step) => readsSecret.test(step));
    const gate = all.findIndex(gateStep);
    return /^ {4}["']?continue-on-error["']?\s*:/m.test(header(block)) || otherShell(text.split(/^jobs:/m)[0]) || otherShell(header(block)) || gate < 0 || (secret >= 0 && gate >= secret);
  });
}

test("deploy checks the commit again only when `changes` checked it in an earlier attempt", (t) => {
  const all = jobs(workflow("deploy-production.yml"));
  const output = join(mkdtempSync(join(tmpdir(), "attempt-")), "output");
  t.after(() => rmSync(join(output, ".."), { recursive: true }));
  // A rerun of failed jobs keeps the outputs of `changes`; a full rerun checks the commit again and records its own attempt.
  const recorded = (attempt) => {
    const step = steps(all["changes"]).find((text) => /^(?: {8})?id: checked$/m.test(text));
    const script = /^ {8}run: (.*\n(?: {10}.*\n)*)/m.exec(step)[1].split("\n").find((line) => line.includes("attempt="));
    if (!script) return "";
    writeFileSync(output, "");
    assert.equal(spawnSync("bash", ["-c", script], { env: { ...process.env, GITHUB_RUN_ATTEMPT: attempt, GITHUB_OUTPUT: output } }).status, 0);
    return readFileSync(output, "utf8").trim().replace("attempt=", "");
  };
  assert.match(header(all["changes"]), /^ {6}attempt: \$\{\{ steps\.checked\.outputs\.attempt \}\}$/m);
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
  const renamed = text.replace(/^( {6}- name: ).*$/gm, "$1No secrets here");
  assert.deepEqual(ungatedJobs(renamed), [], "a step name is no secret");
  const run = "        run: bash .github/scripts/release-gate.sh\n";
  for (const broken of [
    "",
    `        if: false\n${run}`,
    `        continue-on-error: true\n${run}`,
    `        shell: echo {0}\n${run}`,
    `        "continue-on-error": true\n${run}`,
    `        'if': false\n${run}`,
    `${run}        env:\n          TOKEN: \${{ secrets.TOKEN }}\n`,
    `${run}        env:\n          TOKEN: \${{ secrets['TOKEN'] }}\n`,
    `${run}        env:\n          ALL: \${{ toJSON(secrets) }}\n`,
  ]) {
    assert.deepEqual(ungatedJobs(text.replaceAll(run, broken)), gated, broken || "the gate removed");
  }
  const shell = "defaults:\n  run:\n    shell: echo {0}\n";
  for (const broken of [text.replace(/^jobs:/m, `${shell}$&`), text.replace(/^ {4}steps:/gm, `${shell.replace(/^/gm, "    ").trimEnd()}\n$&`)]) {
    assert.notDeepEqual(ungatedJobs(broken), [], "a shell that does not run the gate");
  }
  const all = jobs(text);
  const waitsForChanges = (name) =>
    name === "changes" ||
    /^ {4}needs: \[?([\w, ]+)/m.exec(all[name])?.[1].split(/, */).some((need) => waitsForChanges(need.trim())) === true;
  assert.deepEqual(Object.keys(all).filter((name) => !waitsForChanges(name)), [], "a job runs before the commit is checked");
});

// What is wrong with the job that asks production, or nothing. `text` is the deploy workflow.
function liveCheckProblems(text) {
  const problems = [];
  const expect = (good, problem) => good || problems.push(problem);
  const all = jobs(text);
  const block = all["live_check"] ?? "";
  const needs = (name) => /^ {4}needs: \[?([\w, ]+)/m.exec(all[name])?.[1].split(/, */) ?? [];
  expect(/^ {10}fetch-depth: 0$/m.test(block), "the serving commit is not in a shallow checkout");
  expect(needs("live_check").includes("migrate_plan"), "the check does not wait for the plan");
  expect(needs("migrate_apply").includes("live_check") && !/always\(\)|cancelled\(\)|failure\(\)/.test(header(all["migrate_apply"])), "production migrates before the check");
  expect(needs("deploy").includes("live_check") && /&&\n? *needs\.live_check\.result == 'success' &&/.test(header(all["deploy"])), "the deploy does not need the check");
  for (const name of ["migrate_plan", "live_check"]) expect(!/^ {4}["']?(?:if|continue-on-error)["']?\s*:/m.test(header(all[name] ?? "")), `${name} can be skipped`);
  const found = block ? steps(block) : [];
  const check = found.find((step) => step.includes("python3 scripts/live_base_check.py")) ?? "";
  expect(!/^(?: {8})?["']?(?:if|continue-on-error|shell)["']?\s*:|\|\||set \+e/m.test(check), "the check can be skipped or its failure ignored");
  expect(check.includes("--worker two-bot-next-production "), "the Worker is not asked");
  const ledger = check.indexOf('python3 scripts/live_ledger.py "$RUNNER_TEMP/plan/production-migrate-manifest.json" "$RUNNER_TEMP"\n');
  expect(ledger > 0 && ledger < check.indexOf("python3 scripts/live_base_check.py"), "nothing reads the ledgers of the plan");
  for (const chain of ["cutover", "store"]) expect(check.includes(`--pg "crates/${chain}/migrations/=$RUNNER_TEMP/${chain}.json" \\\n`), `the ${chain} migrations are not checked`);
  expect(/ -- python3 scripts\/check_migration_rollback_safe\.py --base \{base\}\n/.test(check), "the pending migrations are not checked");
  const upload = steps(all["migrate_plan"]).find((step) => step.includes("name: production-migrate-plan")) ?? "";
  expect(upload && !/^ {8}["']?if["']?\s*:/m.test(upload), "a plan without pending migrations is not uploaded");
  expect(/^ {10}command: deploy .* --tag \$\{\{ github\.sha \}\} --var RELEASE_SHA:\$\{\{ github\.sha \}\} /m.test(all["deploy"]), "the version has no mark");
  return problems;
}

test("a deploy asks production before it changes anything", () => {
  const text = workflow("deploy-production.yml");
  assert.deepEqual(liveCheckProblems(text), []);
  const block = jobs(text)["live_check"];
  const inJob = (from, to) => text.replace(block, () => block.replace(from, () => to));
  const ask = "      - name: Ask production\n";
  for (const [broken, problem] of [
    [inJob("fetch-depth: 0", "fetch-depth: 1"), /shallow/],
    [text.replace("needs: [changes, migrate_plan]", "needs: [changes]"), /wait for the plan/],
    [text.replace("needs: [changes, migrate_plan, live_check]", "needs: [changes, migrate_plan]"), /migrates before the check/],
    [text.replace("if: needs.migrate_plan.outputs.pending == 'true'", "if: always() && needs.migrate_plan.outputs.pending == 'true'"), /migrates before the check/],
    [text.replace("needs: [changes, live_check, migrate_apply]", "needs: [changes, migrate_apply]"), /does not need the check/],
    [text.replace("needs.live_check.result == 'success' &&", ""), /does not need the check/],
    [text.replace("  live_check:\n", "  live_check:\n    if: false\n"), /live_check can be skipped/],
    [text.replace("  live_check:\n", "  live_check:\n    continue-on-error: true\n"), /live_check can be skipped/],
    [text.replace("  migrate_plan:\n", "  migrate_plan:\n    if: false\n"), /migrate_plan can be skipped/],
    [inJob(ask, `${ask}        if: false\n`), /skipped or its failure/],
    [inJob(ask, `${ask}        "continue-on-error": true\n`), /skipped or its failure/],
    [inJob(ask, `${ask}        shell: echo {0}\n`), /skipped or its failure/],
    [inJob("--base {base}\n", "--base {base} || true\n"), /skipped or its failure/],
    [inJob("--worker two-bot-next-production ", ""), /Worker is not asked/],
    [inJob(/ +python3 scripts\/live_ledger\.py .*\n/, ""), /nothing reads the ledgers/],
    ...["cutover", "store"].map((chain) => [inJob(new RegExp(` +--pg "crates/${chain}/.*\n`), ""), new RegExp(`${chain} migrations are not checked`)]),
    [inJob("--base {base}\n", "--base main\n"), /pending migrations are not checked/],
    [text.replace("      - name: Upload the plan and the runner\n", "$&        if: steps.plan.outputs.pending == 'true'\n"), /is not uploaded/],
    [text.replace("--tag ${{ github.sha }} ", ""), /no mark/],
    [text.replace("--var RELEASE_SHA:${{ github.sha }} ", ""), /no mark/],
  ]) {
    assert.notEqual(broken, text, `${problem} changed nothing`);
    assert.match(liveCheckProblems(broken).join("\n"), problem);
  }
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
