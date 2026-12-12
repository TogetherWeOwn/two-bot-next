import { test } from "node:test";
import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import { control, REFUSAL_REASONS } from "../scripts/production-ownership-control.mjs";

const PRODUCTION = "https://two-bot-next-production.fixture.workers.dev/";
const STAGING = "https://two-bot-next-staging.fixture.workers.dev/";
const args = {
  url: PRODUCTION, productionUrl: PRODUCTION, stagingUrl: STAGING,
  token: "synthetic-control-token-not-a-secret-12345",
  actor: "fixture-operator", expectedEpoch: 1, expectedDeploymentId: "B",
};
function sender(owner: object | null, deploymentId = "B", running = false) {
  const calls: RequestInit[] = [];
  return {
    calls,
    send: async (_url: URL, init: RequestInit) => {
      calls.push(init);
      if (init.method === "GET") {
        return Response.json({ deploymentId, owner, running }, { headers: { "x-two-bot-exact-takeover": "1" } });
      }
      const change = JSON.parse(String(init.body));
      return Response.json({ deploymentId, running: false, owner: {
        deploymentId: change.action === "fence" ? null : deploymentId, epoch: change.expectedEpoch + 1,
        phase: change.action === "fence" ? "fenced" : "active",
      } });
    },
  };
}

test("client pins the approved production origin before any request", async () => {
  const noSend = () => { throw new Error("must not send"); };
  for (const url of [STAGING, "https://attacker.invalid/", `${PRODUCTION}unexpected`, `${PRODUCTION}?secret=x`,
      "http://two-bot-next-production.fixture.workers.dev/", "https://two-bot-next-production.fixture.workers.dev:8443/"]) {
    await assert.rejects(control({ ...args, url, action: "takeover" }, noSend));
  }
  await assert.rejects(control({ ...args, url: "https://other-production.fixture.workers.dev/" }, noSend));
  await assert.rejects(control({ ...args, stagingUrl: PRODUCTION }, noSend));
  await assert.rejects(control({ ...args, token: "", action: "preflight" }, noSend));
  await assert.rejects(control({ ...args, action: "deploy" }, noSend));
  assert.deepEqual(await control({ ...args, action: "preflight" }, noSend), { configured: true });
});

test("status reads without starting and refuses deployment or running mismatches", async () => {
  const s = sender({ epoch: 3, deploymentId: "B", phase: "active" });
  const state = await control({ ...args, action: "status" }, s.send);
  assert.equal(state.owner.epoch, 3);
  assert.equal(s.calls.length, 1);
  assert.equal(s.calls[0]!.redirect, "error");
  const moved = sender({ epoch: 3, deploymentId: "B", phase: "active" }, "C");
  await assert.rejects(control({ ...args, action: "status" }, moved.send, async () => {}), /deployment mismatch/);
  assert.equal(moved.calls.length, 34);
  assert.ok(moved.calls.every((call) => call.method === "GET"));
  const running = sender({ epoch: 3, deploymentId: "B", phase: "active" }, "B", true);
  await assert.rejects(control({ ...args, action: "status" }, running.send), /not confirmed/);
  assert.equal(running.calls.length, 1);
  let bogusCalls = 0;
  await assert.rejects(control({ ...args, action: "status" }, async () => {
    bogusCalls++;
    return Response.json({ bogus: true });
  }, async () => {}), /Ownership control invalid response attempts=34 /);
  assert.equal(bogusCalls, 34);
});

test("takeover posts exactly the read epoch and confirms the transition", async () => {
  const s = sender({ epoch: 3, deploymentId: "B", phase: "active" });
  const result = await control({ ...args, action: "takeover", expectedEpoch: 3 }, s.send);
  assert.equal(result.owner.epoch, 4);
  assert.equal(result.owner.phase, "active");
  assert.equal(s.calls.length, 2);
  assert.deepEqual(JSON.parse(String(s.calls[1]!.body)), { action: "takeover", actor: args.actor, expectedEpoch: 3 });
});

test("fenced recovery requires a stopped matching epoch before takeover", async () => {
  const recovery = { ...args, action: "takeover-fenced", releaseFence: true, expectedEpoch: 3 };
  for (const s of [
    sender({ epoch: 4, deploymentId: null, phase: "fenced" }),
    sender({ epoch: 3, deploymentId: "B", phase: "fenced" }),
    sender({ epoch: 3, deploymentId: "B", phase: "active" }),
    sender({ epoch: 3, deploymentId: null, phase: "fenced" }, "B", true),
    sender({ epoch: 3, deploymentId: null, phase: "fenced" }, "C"),
  ]) {
    await assert.rejects(control(recovery, s.send));
    assert.deepEqual(s.calls.map((call) => call.method), ["GET"]);
  }
});

test("the exact takeover capability requires a pinned Worker with authenticated support", async () => {
  const current = sender({ epoch: 3, deploymentId: "B", phase: "active" }, "B", true);
  assert.deepEqual(await control({ ...args, action: "takeover-capability" }, current.send),
    { deploymentId: "B", exactTakeover: true });
  assert.deepEqual(current.calls.map((call) => call.method), ["GET"]);
  const methods: string[] = [];
  await assert.rejects(control({ ...args, action: "takeover-fenced", releaseFence: true }, async (_url, init) => {
    methods.push(String(init.method));
    return Response.json({ deploymentId: "B", owner: { phase: "fenced", deploymentId: null, epoch: 1 }, running: false });
  }), /does not support exact takeover/);
  assert.deepEqual(methods, ["GET"]);
});

test("the release fence requires a confirmed stop and excludes ordinary takeover", async () => {
  const actor = `production-schema-release:123:${"a".repeat(40)}`;
  const held = { deploymentId: null, phase: "fenced", epoch: 4, oldEpoch: 3, actor };
  const active = { deploymentId: "B", phase: "active", epoch: 3 };
  for (const running of [true, false]) {
    const calls: string[] = [];
    const result = control({ ...args, action: "fence-exact", expectedEpoch: 3, actor }, async (_url, init) => {
      calls.push(String(init.method));
      if (init.method === "GET") return Response.json({ deploymentId: "B", running: true, owner: active });
      assert.deepEqual(JSON.parse(String(init.body)), {
        action: "fence-exact", actor, expectedEpoch: 3, expectedDeploymentId: "B",
      });
      return Response.json({ deploymentId: "B", running, owner: held });
    });
    if (running) await assert.rejects(result, /shutdown was not confirmed/);
    else assert.equal((await result).owner.epoch, 4);
    assert.deepEqual(calls, ["GET", "POST"]);
  }
  for (const action of ["takeover", "unreserved", "fence"]) {
    const blocked = sender(held);
    await assert.rejects(control({ ...args, action, expectedEpoch: 4, releaseFence: true }, blocked.send),
      /Protected schema recovery owns the fence/);
    assert.deepEqual(blocked.calls.map((call) => call.method), ["GET"]);
  }
});

test("fenced recovery never retries an interrupted takeover at a new epoch", async () => {
  const recovery = { ...args, action: "takeover-fenced", releaseFence: true, expectedEpoch: 3 };
  for (const interrupt of [true, false]) {
    const calls: string[] = [];
    const operation = control(recovery, async (_url: URL, init: RequestInit) => {
      calls.push(String(init.method));
      if (init.method === "GET") {
        return Response.json({ deploymentId: "B", running: false,
          owner: { epoch: 3, deploymentId: null, phase: "fenced" } }, { headers: { "x-two-bot-exact-takeover": "1" } });
      }
      assert.deepEqual(JSON.parse(String(init.body)), {
        action: "takeover-exact", actor: args.actor, expectedEpoch: 3, expectedDeploymentId: "B",
      });
      if (interrupt) throw new Error("fixture lost the acknowledgement");
      return Response.json({ deploymentId: "B", running: false,
        owner: { epoch: 4, deploymentId: "B", phase: "active", actor: args.actor } });
    }, async () => { assert.fail("fenced takeover must never retry"); });
    if (interrupt) {
      await assert.rejects(operation, /Ownership control request failed/);
    } else {
      assert.equal((await operation).owner.epoch, 4);
    }
    assert.deepEqual(calls, ["GET", "POST"]);
  }
});

test("protected legacy transitions use one pinned GET and one epoch-fenced POST", async () => {
  const fenceActor = `production-schema-release:123:${"a".repeat(40)}`;
  const recoveryActor = `github-actions:123:${"b".repeat(40)}`;
  const active = { deploymentId: "B", epoch: 3, phase: "active", actor: recoveryActor };
  const fenced = { deploymentId: null, epoch: 4, oldEpoch: 3, phase: "fenced", actor: fenceActor };
  for (const [action, wireAction, owner, actor, running, next] of [
    ["fence-legacy", "fence", active, fenceActor, true, fenced],
    ["takeover-legacy-fenced", "takeover", fenced, recoveryActor, false, { ...active, epoch: 5, oldEpoch: 4 }],
  ] as const) {
    for (const outcome of ["committed", "lost-reply", "version-changed"]) {
      const calls: string[] = [];
      const operation = control({ ...args, action, expectedEpoch: owner.epoch, actor, releaseFence: true },
        async (_url: URL, init: RequestInit) => {
          calls.push(String(init.method));
          if (init.method === "GET") return Response.json({ deploymentId: "B", running, owner });
          assert.deepEqual(JSON.parse(String(init.body)), { action: wireAction, expectedEpoch: owner.epoch, actor });
          if (outcome === "lost-reply") return Response.json({ reason: "operation_failed" }, { status: 503 });
          return Response.json({ deploymentId: outcome === "version-changed" ? "C" : "B", running: false, owner: next });
        }, async () => { assert.fail("protected legacy transitions must never retry"); });
      if (outcome === "committed") assert.deepEqual((await operation).owner, next);
      else await assert.rejects(operation);
      assert.deepEqual(calls, ["GET", "POST"]);
    }
  }
});

test("protected legacy takeover refuses the wrong version, protocol or stopped epoch before posting", async () => {
  const actor = `production-schema-release:123:${"a".repeat(40)}`;
  const recovery = { ...args, action: "takeover-legacy-fenced", expectedEpoch: 3, actor, releaseFence: true };
  const owner = { deploymentId: null, epoch: 3, phase: "fenced", actor };
  const stopped = { deploymentId: "B", running: false, owner };
  for (const state of [{ ...stopped, deploymentId: "C" }, { ...stopped, running: true },
    { ...stopped, owner: { ...owner, epoch: 4 } }, { ...stopped, owner: { ...owner, deploymentId: "B" } },
    { ...stopped, owner: { ...owner, actor: "ordinary-rollback" } }, stopped]) {
    const calls: string[] = [];
    await assert.rejects(control(recovery, async (_url: URL, init: RequestInit) => {
      calls.push(String(init.method));
      return Response.json(state, state === stopped ? { headers: { "x-two-bot-exact-takeover": "1" } } : {});
    }));
    assert.deepEqual(calls, ["GET"]);
  }
});

test("routine takeover refuses to unpark a fenced/pristine singleton", async () => {
  for (const owner of [null, { epoch: 2, deploymentId: null, phase: "fenced" }]) {
    const s = sender(owner);
    await assert.rejects(control({ ...args, action: "takeover", expectedEpoch: 2 }, s.send), /explicit production release required/);
    assert.equal(s.calls.length, 1);
  }
  const s = sender(null);
  assert.equal((await control({ ...args, action: "takeover", expectedEpoch: 0, releaseFence: true }, s.send)).owner.epoch, 1);
  await assert.rejects(control({ ...args, actor: "", action: "takeover" }, sender(null).send));
});

test("fence parks all versions and confirms the parked shape", async () => {
  const s = sender({ epoch: 3, deploymentId: "B", phase: "active" });
  const result = await control({ ...args, action: "fence", expectedEpoch: 3 }, s.send);
  assert.equal(result.owner.phase, "fenced");
  assert.equal(result.owner.deploymentId, null);
  assert.deepEqual(JSON.parse(String(s.calls[1]!.body)), { action: "fence", actor: args.actor, expectedEpoch: 3 });
});

test("client never retries authentication, validation or epoch conflicts", async () => {
  for (const status of [401, 400, 405, 409]) {
    let calls = 0;
    await assert.rejects(control({ ...args, action: "takeover", takeoverRetryDelayMs: 1 }, async () => {
      calls++;
      return new Response("synthetic-private-body", { status });
    }), new RegExp(`HTTP ${status}`));
    assert.equal(calls, 1);
  }
  let calls = 0;
  await assert.rejects(control({ ...args, action: "takeover", takeoverRetryDelayMs: 1 }, async (_url, init) => {
    calls++;
    if (init.method === "GET") return Response.json({ deploymentId: "B", owner: { epoch: 3, deploymentId: "B", phase: "active" }, running: false });
    return new Response("conflict", { status: 409 });
  }), /HTTP 409/);
  assert.equal(calls, 2);
});

test("client retries only 5xx takeover POSTs, re-reading first", async () => {
  const script = [
    { method: "GET", status: 200, body: { deploymentId: "B", owner: { epoch: 3, deploymentId: "B", phase: "active" }, running: false } },
    { method: "POST", status: 503, body: { error: "ownership_fenced", reason: "storage_unavailable" } },
    { method: "GET", status: 200, body: { deploymentId: "B", owner: { epoch: 3, deploymentId: "B", phase: "active" }, running: false } },
    { method: "POST", status: 200, body: { deploymentId: "B", owner: { epoch: 4, deploymentId: "B", phase: "active" }, running: false } },
  ];
  const calls: string[] = [];
  const waits: number[] = [];
  const result = await control({ ...args, action: "takeover", expectedEpoch: 3, takeoverRetryDelayMs: 5 }, async (_url, init) => {
    calls.push(init.method!);
    const entry = script.shift()!;
    assert.equal(entry.method, init.method);
    return new Response(JSON.stringify(entry.body), { status: entry.status });
  }, async (ms) => { waits.push(ms); });
  assert.equal(result.owner.epoch, 4);
  assert.deepEqual(calls, ["GET", "POST", "GET", "POST"]);
  assert.deepEqual(waits, [5]);
});

test("a 5xx after a committed takeover is confirmed by GET, never re-posted", async () => {
  const calls: string[] = [];
  const result = await control({ ...args, action: "takeover", expectedEpoch: 3, takeoverRetryDelayMs: 5 }, async (_url, init) => {
    calls.push(init.method!);
    if (calls.length === 1) return Response.json({ deploymentId: "B", owner: { epoch: 3, deploymentId: "B", phase: "active" }, running: false });
    if (calls.length === 2) return new Response(JSON.stringify({ error: "ownership_fenced", reason: "storage_unavailable" }), { status: 503 });
    return Response.json({ deploymentId: "B", owner: { epoch: 4, deploymentId: "B", phase: "active" }, running: false });
  }, async () => {});
  assert.equal(result.owner.epoch, 4);
  assert.deepEqual(calls, ["GET", "POST", "GET"]);
});

test("client refuses unconfirmed transitions and never reflects response bodies", async () => {
  const leak = `synthetic-leak-${"q".repeat(40)}`;
  await assert.rejects(control({ ...args, action: "takeover" }, async (_url, init) =>
    Response.json(init.method === "GET" ? { deploymentId: "B", owner: { epoch: 3, deploymentId: "B", phase: "active" }, running: false }
      : { deploymentId: "B", owner: { epoch: 4, deploymentId: "B", phase: "active" }, running: true })), /not confirmed/);
  for (const body of [{ error: "ownership_fenced", reason: leak }, `${leak} plain text`, { bogus: true }]) {
    const message = await control({ ...args, action: "status" }, async () =>
      new Response(typeof body === "string" ? body : JSON.stringify(body), { status: 503 })).then(
        () => assert.fail("expected rejection"), (error: Error) => error.message);
    assert.doesNotMatch(message, new RegExp(leak));
  }
  await assert.rejects(control({ ...args, action: "status", expectedDeploymentId: "not valid!!" }, sender(null).send), /Expected deployment id is invalid/);
});

test("status waits out deploy propagation, then reads the new version", async () => {
  const owner = { epoch: 3, deploymentId: "A", phase: "active" };
  const answers = [
    () => Response.json({ error: "ownership_fenced", reason: "deployment_mismatch" }, { status: 503 }),
    () => Response.json({ deploymentId: "A", owner, running: true }),
    () => Response.json({ deploymentId: "B", owner, running: false }),
  ];
  const calls: RequestInit[] = [];
  const waits: number[] = [];
  const state = await control({ ...args, action: "status" }, async (_url: URL, init: RequestInit) => {
    calls.push(init);
    return answers.shift()!();
  }, async (ms: number) => { waits.push(ms); });
  assert.equal(state.deploymentId, "B");
  assert.equal(calls.length, 3);
  assert.deepEqual(waits, [10000, 10000]);
});

test("status never retries other refusals", async () => {
  for (const [status, reason] of [[503, "storage_unavailable"], [401, "deployment_mismatch"], [409, "epoch_conflict"]] as const) {
    let calls = 0;
    await assert.rejects(control({ ...args, action: "status" }, async () => {
      calls += 1;
      return Response.json({ reason }, { status });
    }, async () => {}), /Ownership control failed/);
    assert.equal(calls, 1, `${status} ${reason}`);
  }
  let calls = 0;
  await assert.rejects(control({ ...args, action: "status" }, async () => {
    calls += 1;
    return Response.json({ deploymentId: "B", owner: null, running: true });
  }, async () => {}), /not confirmed/);
  assert.equal(calls, 1);
});

test("unbound rollback status retries edge propagation and accepts the owning deployment", async () => {
  const current = { deploymentId: "A", owner: { epoch: 3, deploymentId: "A", phase: "active" }, running: true };
  let calls = 0;
  const state = await control({ ...args, action: "status", expectedDeploymentId: undefined }, async () => {
    calls++;
    return calls === 1 ? Response.json({ reason: "deployment_mismatch" }, { status: 503 }) : Response.json(current);
  }, async () => {});
  assert.deepEqual(state, current);
  assert.equal(calls, 2);
});

test("production refusal vocabulary equals the Worker OwnershipRefused set and the staging client set", async () => {
  const srcDir = new URL("../src/", import.meta.url);
  const sources = readdirSync(srcDir, { recursive: true }).filter((name) => name.endsWith(".ts"))
    .map((name) => readFileSync(new URL(name, srcDir), "utf8"));
  const fallback = sources.join("\n").match(/instanceof OwnershipRefused \? error\.reason : "([a-z_]+)"/)?.[1];
  assert.ok(fallback, "refused() fallback reason missing");
  const thrown = sources.flatMap((source) => [...source.matchAll(/new OwnershipRefused\("([a-z_]+)"\)/g)].map((match) => match[1]));
  const constructed = sources.reduce((count, source) => count + (source.match(/new OwnershipRefused\(/g) ?? []).length, 0);
  assert.equal(constructed, thrown.length, "every OwnershipRefused construction needs a literal reason");
  const worker = [...new Set([...thrown, fallback])].sort();
  const { REFUSAL_REASONS: STAGING_REFUSAL_REASONS } = await import("../scripts/ownership-control.mjs");
  assert.deepEqual([...REFUSAL_REASONS].sort(), worker, "production refusal set diverged from the Worker");
  assert.deepEqual([...STAGING_REFUSAL_REASONS].sort(), worker, "staging refusal set diverged from the Worker");
});

test("recognized refusal reasons print as themselves and anything else prints as unrecognized", async () => {
  const refusal = (body: string) => control({ ...args, action: "status", statusAttempts: 1 }, async () =>
    new Response(body, { status: 503 }), async () => {}).then(() => assert.fail("expected rejection"), (error: Error) => error.message);
  for (const reason of REFUSAL_REASONS) {
    assert.match(await refusal(JSON.stringify({ error: "ownership_fenced", reason })), new RegExp(`reason=${reason} attempts=1 `));
  }
  const leak = `synthetic_leak_${"q".repeat(40)}`;
  for (const reason of ["NOT_OWNER", " not_owner", "not_owner ", `not_owner${leak}`, "stop_failed", leak, "__proto__", ["not_owner"]]) {
    assert.match(await refusal(JSON.stringify({ error: "ownership_fenced", reason })), /reason=unrecognized attempts=1 /);
  }
  assert.match(await refusal("not json"), /reason=unrecognized attempts=1 /);
});

test("a fence is never confirmed by a competing takeover at the posted epoch", async () => {
  const calls: string[] = [];
  const active = (epoch: number) => ({ deploymentId: "B", owner: { epoch, deploymentId: "B", phase: "active" }, running: false });
  await assert.rejects(control({ ...args, expectedDeploymentId: undefined, action: "fence", expectedEpoch: 1, takeoverRetryDelayMs: 5 },
    async (_url, init) => {
      calls.push(init.method!);
      if (calls.length === 2) return new Response(JSON.stringify({ error: "ownership_fenced", reason: "storage_unavailable" }), { status: 503 });
      return Response.json(active(calls.length === 1 ? 1 : 2));
    }, async () => {}), /not confirmed/);
  assert.deepEqual(calls, ["GET", "POST", "GET"]);
});

test("a fence whose POST wrote nothing is re-posted at the unchanged epoch", async () => {
  const calls: string[] = [];
  const result = await control({ ...args, expectedDeploymentId: undefined, action: "fence", expectedEpoch: 1, takeoverRetryDelayMs: 5 },
    async (_url, init) => {
      calls.push(init.method!);
      if (calls.length === 2) return new Response(JSON.stringify({ error: "ownership_fenced", reason: "storage_unavailable" }), { status: 503 });
      if (init.method === "POST") {
        return Response.json({ deploymentId: "B", running: false, owner: { epoch: 2, deploymentId: null, phase: "fenced" } });
      }
      return Response.json({ deploymentId: "B", owner: { epoch: 1, deploymentId: "B", phase: "active" }, running: false });
    }, async () => {});
  assert.equal(result.owner.phase, "fenced");
  assert.deepEqual(calls, ["GET", "POST", "GET", "POST"]);
});

test("a fence whose first read failed never re-posts at a competing owner's epoch", async () => {
  const calls: string[] = [];
  await assert.rejects(control({ ...args, expectedDeploymentId: undefined, action: "fence", expectedEpoch: 1, takeoverRetryDelayMs: 5 },
    async (_url, init) => {
      calls.push(init.method!);
      if (calls.length === 1) return new Response(JSON.stringify({ error: "ownership_fenced", reason: "storage_unavailable" }), { status: 503 });
      return Response.json({ deploymentId: "B", owner: { epoch: 2, deploymentId: "B", phase: "active" }, running: false });
    }, async () => {}), /not confirmed/);
  assert.deepEqual(calls, ["GET", "GET"]);
});
