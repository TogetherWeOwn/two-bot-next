import { test } from "node:test";
import assert from "node:assert/strict";
import worker, { type Env } from "../src/index.ts";
import {
  DASHBOARD_CLIENT_ID_HEADER,
  DASHBOARD_CLIENT_SECRET_HEADER,
  OPS_SUMMARY_PATH,
} from "../src/ops-dashboard.ts";

const DEPLOYMENT = "synthetic-dual-gate-deployment";
const CLIENT_ID = "synthetic-dual-gate-client-id-0123456789";
const CLIENT_SECRET = "synthetic-dual-gate-client-secret-0123456789abcdef";
const SCRAPE_TOKEN = "synthetic-dual-gate-scrape-token-0123456789abcdef";
const WRONG_BEARER = "Bearer wrong-bearer-not-a-secret-0123456789";
const SUMMARY_BODY =
  '{"components":[["process","ready"],["gateway","down"]],"jobs":{},"build_revision":"synthetic","build_id":"synthetic"}';
const BURST = 10;

const dashCreds = {
  [DASHBOARD_CLIENT_ID_HEADER]: CLIENT_ID,
  [DASHBOARD_CLIENT_SECRET_HEADER]: CLIENT_SECRET,
};
const wrongDashCreds = {
  [DASHBOARD_CLIENT_ID_HEADER]: "wrong-client-id-not-a-secret-0123456789",
  [DASHBOARD_CLIENT_SECRET_HEADER]: "wrong-client-secret-not-a-secret-0123456789",
};
const bearer = { authorization: `Bearer ${SCRAPE_TOKEN}` };
const wrongBearer = { authorization: WRONG_BEARER };

function workerEnv(secrets?: { id?: string; secret?: string; scrape?: string }) {
  const calls: Request[] = [];
  const env = {
    CF_VERSION_METADATA: { id: DEPLOYMENT },
    OPS_DASHBOARD_CLIENT_ID: secrets?.id,
    OPS_DASHBOARD_CLIENT_SECRET: secrets?.secret,
    METRICS_SCRAPE_TOKEN: secrets?.scrape,
    REDIRECT_MAPPINGS_JSON: "[]",
    TWO_BOT: {
      getByName: () => ({
        fetch: async (r: Request) => {
          calls.push(r);
          return new Response(SUMMARY_BODY, {
            status: 503,
            headers: { "content-type": "application/json" },
          });
        },
      }),
    },
  } as unknown as Env;
  return { env, calls };
}

const bothConfigured = () =>
  workerEnv({ id: CLIENT_ID, secret: CLIENT_SECRET, scrape: SCRAPE_TOKEN });

const ctx = {} as ExecutionContext;
let callerSeq = 0;
const freshCaller = (label: string) => `dual-gate-${label}-${++callerSeq}`;

function summary(
  env: Env,
  ip: string,
  headers: Record<string, string>,
  init?: RequestInit,
) {
  return worker.fetch(
    new Request(`https://w.invalid${OPS_SUMMARY_PATH}`, {
      ...init,
      headers: { ...headers, "cf-connecting-ip": ip },
    }),
    env,
    ctx,
  );
}

async function burst(
  env: Env,
  ip: string,
  headers: Record<string, string>,
  n: number,
  expected: number,
  label: string,
) {
  for (let i = 0; i < n; i++) {
    const res = await summary(env, ip, headers);
    assert.equal(res.status, expected, `${label} ${i + 1}/${n} must be ${expected}`);
    await res.text();
  }
}

async function assertForwards(res: Response, label: string) {
  assert.equal(res.status, 503, `${label} must forward to the container`);
  assert.equal(await res.text(), SUMMARY_BODY, `${label} must proxy the summary body`);
}

async function assertThrottled(res: Response, label: string) {
  assert.equal(res.status, 429, `${label} must be throttled`);
  assert.ok(Number(res.headers.get("retry-after")) >= 1, `${label} must carry retry-after`);
  await res.text();
}

test("wrong scrape-bearer guesses do not spend the dashboard budget", async () => {
  const { env, calls } = bothConfigured();
  const ip = freshCaller("bearer-guesses");
  await burst(env, ip, wrongBearer, BURST, 401, "wrong bearer");
  assert.equal(calls.length, 0, "refused guesses never reach the container");
  await assertForwards(await summary(env, ip, dashCreds), "valid dashboard after bearer guesses");
  assert.equal(calls.length, 1, "only the dashboard forward reaches the container");
});

test("wrong dashboard guesses do not spend the scrape budget (reverse isolation)", async () => {
  const { env, calls } = bothConfigured();
  const ip = freshCaller("dashboard-guesses");
  await burst(env, ip, wrongDashCreds, BURST, 401, "wrong dashboard pair");
  assert.equal(calls.length, 0, "refused guesses never reach the container");
  await assertForwards(await summary(env, ip, bearer), "valid scrape after dashboard guesses");
  assert.equal(calls.length, 1, "only the scrape forward reaches the container");
});

test("legitimate dashboard forwards do not spend the scrape budget", async () => {
  const { env, calls } = bothConfigured();
  const ip = freshCaller("dashboard-burst");
  await burst(env, ip, dashCreds, BURST, 503, "valid dashboard forward");
  assert.equal(calls.length, BURST);
  await assertForwards(await summary(env, ip, bearer), "valid scrape after dashboard burst");
  assert.equal(calls.length, BURST + 1);
});

test("legitimate scrape forwards do not lock out a dashboard-only request", async () => {
  const { env, calls } = bothConfigured();
  const ip = freshCaller("scrape-burst");
  await burst(env, ip, bearer, BURST, 503, "valid scrape forward");
  assert.equal(calls.length, BURST);
  await assertForwards(await summary(env, ip, dashCreds), "valid dashboard after scrape burst");
  assert.equal(calls.length, BURST + 1);
});

test("scrape 429 is a hard fence for bearer-presenting requests, valid dashboard pair included", async () => {
  {
    const { env, calls } = bothConfigured();
    const ip = freshCaller("fence-valid-bearer");
    await burst(env, ip, bearer, BURST, 503, "valid scrape forward");
    assert.equal(calls.length, BURST);
    await assertThrottled(
      await summary(env, ip, { ...bearer, ...dashCreds }),
      "both credentials while scrape-throttled",
    );
    assert.equal(calls.length, BURST, "fenced attempts never reach the container");
  }
  {
    const { env, calls } = bothConfigured();
    const ip = freshCaller("fence-wrong-bearer");
    await burst(env, ip, wrongBearer, BURST, 401, "wrong bearer");
    await assertThrottled(
      await summary(env, ip, { ...wrongBearer, ...dashCreds }),
      "wrong bearer plus valid dashboard while scrape-throttled",
    );
    assert.equal(calls.length, 0, "fenced attempts never reach the container");
  }
});

test("dashboard 429 cannot be bypassed by adding a wrong bearer", async () => {
  const { env, calls } = bothConfigured();
  const ip = freshCaller("dashboard-fence");
  await burst(env, ip, dashCreds, BURST, 503, "valid dashboard forward");
  assert.equal(calls.length, BURST);
  await assertThrottled(
    await summary(env, ip, { ...wrongBearer, ...dashCreds }),
    "wrong bearer plus valid dashboard while dashboard-throttled",
  );
  assert.equal(calls.length, BURST, "throttled attempts never reach the container");
});

test("each gate still throttles its own legitimate burst", async () => {
  {
    const { env, calls } = bothConfigured();
    const ip = freshCaller("own-scrape");
    await burst(env, ip, bearer, BURST, 503, "valid scrape forward");
    await assertThrottled(await summary(env, ip, bearer), "scrape burst + 1");
    assert.equal(calls.length, BURST, "throttled attempts never reach the container");
  }
  {
    const { env, calls } = bothConfigured();
    const ip = freshCaller("own-dashboard");
    await burst(env, ip, dashCreds, BURST, 503, "valid dashboard forward");
    await assertThrottled(await summary(env, ip, dashCreds), "dashboard burst + 1");
    assert.equal(calls.length, BURST, "throttled attempts never reach the container");
  }
});

test("each gate still throttles its own guessing", async () => {
  {
    const { env, calls } = bothConfigured();
    const ip = freshCaller("guess-scrape");
    await burst(env, ip, wrongBearer, BURST, 401, "wrong bearer");
    await assertThrottled(await summary(env, ip, wrongBearer), "wrong bearer burst + 1");
    assert.equal(calls.length, 0);
  }
  {
    const { env, calls } = bothConfigured();
    const ip = freshCaller("guess-dashboard");
    await burst(env, ip, wrongDashCreds, BURST, 401, "wrong dashboard pair");
    await assertThrottled(await summary(env, ip, wrongDashCreds), "wrong dashboard burst + 1");
    assert.equal(calls.length, 0);
  }
});

test("either valid credential forwards, alone or combined with a wrong peer", async () => {
  const { env, calls } = bothConfigured();
  await assertForwards(
    await summary(env, freshCaller("valid-scrape"), bearer),
    "valid scrape alone",
  );
  await assertForwards(
    await summary(env, freshCaller("valid-dashboard"), dashCreds),
    "valid dashboard alone",
  );
  await assertForwards(
    await summary(env, freshCaller("fallthrough"), { ...wrongBearer, ...dashCreds }),
    "wrong bearer plus valid dashboard",
  );
  await assertForwards(
    await summary(env, freshCaller("scrape-first"), { ...bearer, ...wrongDashCreds }),
    "valid bearer plus wrong dashboard",
  );
  assert.equal(calls.length, 4, "every authorized read reaches the container once");
});

test("unconfigured and missing-credential semantics are preserved", async () => {
  {
    const { env, calls } = workerEnv(undefined);
    for (const [label, headers] of [
      ["no credentials", {}],
      ["scrape bearer", bearer],
      ["dashboard pair", dashCreds],
      ["both", { ...bearer, ...dashCreds }],
    ] as const) {
      const res = await summary(env, freshCaller(`unconfigured-${label}`), { ...headers });
      assert.equal(res.status, 404, `unconfigured route with ${label} must 404`);
      await res.text();
    }
    assert.equal(calls.length, 0, "unconfigured routes never reach the container");
  }
  {
    const { env, calls } = workerEnv({ scrape: SCRAPE_TOKEN });
    const res = await summary(env, freshCaller("scrape-only"), dashCreds);
    assert.equal(res.status, 401);
    await res.text();
    assert.equal(calls.length, 0);
  }
  {
    const { env, calls } = workerEnv({ id: CLIENT_ID, secret: CLIENT_SECRET });
    const res = await summary(env, freshCaller("dashboard-only"), bearer);
    assert.equal(res.status, 401);
    await res.text();
    assert.equal(calls.length, 0);
  }
  {
    const { env, calls } = bothConfigured();
    for (const [label, headers] of [
      ["no credentials", {}],
      ["client id only", { [DASHBOARD_CLIENT_ID_HEADER]: CLIENT_ID }],
      ["client secret only", { [DASHBOARD_CLIENT_SECRET_HEADER]: CLIENT_SECRET }],
    ] as const) {
      const res = await summary(env, freshCaller(`missing-${label}`), { ...headers });
      assert.equal(res.status, 401, `${label} must 401 while a gate is configured`);
      await res.text();
    }
    assert.equal(calls.length, 0, "unauthenticated requests never reach the container");
  }
});

test("throttling stays per-caller: a spent caller does not throttle another", async () => {
  const { env, calls } = bothConfigured();
  const spent = freshCaller("spent");
  await burst(env, spent, wrongBearer, BURST, 401, "wrong bearer");
  await assertForwards(
    await summary(env, freshCaller("bystander"), dashCreds),
    "valid dashboard from a different caller",
  );
  assert.equal(calls.length, 1);
});

test("non-GET methods 404 and never reach the container", async () => {
  const { env, calls } = bothConfigured();
  for (const [method, headers] of [
    ["POST", dashCreds],
    ["POST", bearer],
    ["PUT", { ...bearer, ...dashCreds }],
  ] as const) {
    const res = await summary(env, freshCaller(`method-${method}`), { ...headers }, { method });
    assert.equal(res.status, 404, `${method} must 404`);
    await res.text();
  }
  assert.equal(calls.length, 0, "mutations must never reach the container");
});
