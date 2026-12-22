/**
 * Only containerFetch is replaced in the route tests, past SDK 0.3.7's proxy
 * pipe (whose early-cancel rejection is unhandled under Node).
 */
import assert from "node:assert/strict";
import { test, type TestContext } from "node:test";
import { randomBytes } from "node:crypto";
import { DatabaseSync } from "node:sqlite";
import { format } from "node:util";
import worker, { TwoBotContainer, type Env } from "../src/index.ts";
import { DEPLOYMENT_HEADER, OWNER_KEY } from "../src/ownership.ts";
import {
  ACTIONS_PATH,
  MAX_RESPONSE_BYTES,
  RECEIVER_PORT,
  relayReceiverResponse,
  resetIngressLimits,
} from "../src/internal-actions.ts";
import { isRequestId } from "../src/request-id.ts";

const REQUEST_ID = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
const OTHER_ID = "01ARZ3NDEKTSV4RRFFQ69G5FAW";
const PRIVATE = "synthetic-private-receiver-outflow";
const SECRET_SHAPED = `Bearer synthetic-${"credential-0001"}`;
const UNAVAILABLE = {
  ok: false, request_id: REQUEST_ID,
  error: { code: "unavailable", message: "request refused", retryable: true },
};
const encoder = new TextEncoder();

const REFUSALS = [
  { status: 400, code: "malformed", retryable: false },
  { status: 401, code: "unauthorized", retryable: false },
  { status: 401, code: "stale_request", retryable: false },
  { status: 403, code: "action_not_allowed", retryable: false },
  { status: 404, code: "not_found", retryable: false },
  { status: 405, code: "method_not_allowed", retryable: false },
  { status: 408, code: "request_timeout", retryable: true },
  { status: 409, code: "replayed", retryable: false },
  { status: 409, code: "version_conflict", retryable: false },
  { status: 409, code: "in_progress", retryable: true },
  { status: 409, code: "needs_reconciliation", retryable: false },
  { status: 422, code: "discord_rejected", retryable: false },
  { status: 429, code: "rate_limited", retryable: true },
  { status: 500, code: "internal", retryable: true },
  { status: 502, code: "discord_unavailable", retryable: true },
  { status: 502, code: "no_effect", retryable: false },
  { status: 503, code: "busy", retryable: true },
  { status: 504, code: "upstream_timeout", retryable: true },
] as const;

function rustMessage(code: string): string {
  return code === "unauthorized" ? "Signature verification failed" : "Internal action refused";
}

function wireFailure(code: string, retryable: boolean, requestId = REQUEST_ID) {
  return {
    ok: false, request_id: requestId,
    error: { code, message: rustMessage(code), retryable },
  };
}

function projectedFailure(code: string, retryable: boolean, requestId = REQUEST_ID) {
  return {
    ok: false, request_id: requestId,
    error: { code, message: "request refused", retryable },
  };
}

const SUCCESSES: { name: string; value: Record<string, unknown> }[] = [
  { name: "announcement.post", value: { ok: true, result: { message_id: "222333444555666777" }, request_id: REQUEST_ID } },
  { name: "event.upsert created", value: { ok: true, result: { outcome: "created", event_id: "333444555666777888" }, request_id: REQUEST_ID } },
  { name: "event.upsert updated", value: { ok: true, result: { outcome: "updated", event_id: "333444555666777888" }, request_id: REQUEST_ID } },
  { name: "event.cancel cancelled", value: { ok: true, result: { outcome: "cancelled", event_id: "333444555666777888" }, request_id: REQUEST_ID } },
  {
    name: "event.read",
    value: {
      ok: true,
      result: {
        outcome: "observed", event_id: "333444555666777888", name: "synthetic-raid-night",
        starts_at: "2026-11-02T20:00:00.000Z", location: "synthetic-voice-room",
        status: "scheduled", observed_at: "2026-10-21T00:00:00.000Z",
      },
      request_id: REQUEST_ID,
    },
  },
  {
    name: "settings.get",
    value: {
      ok: true,
      result: { key: "moderation.gates", value: { slowmode: 5 }, source: "override" },
      version: 7, request_id: REQUEST_ID,
    },
  },
  {
    name: "settings.set saved",
    value: { ok: true, result: { key: "moderation.gates", outcome: "saved" }, version: 8, request_id: REQUEST_ID },
  },
  {
    name: "settings.set unset",
    value: { ok: true, result: { key: "moderation.gates", outcome: "unset" }, version: 0, request_id: REQUEST_ID },
  },
  {
    name: "automations.export",
    value: {
      ok: true,
      result: { version: 1, commands: [{ name: "ping", description: "synthetic", template: "pong", text_trigger: "!ping" }] },
      request_id: REQUEST_ID,
    },
  },
  {
    name: "automations.import",
    value: { ok: true, result: { imported: 2, skipped: 1, conflicts: ["synthetic-dup"] }, request_id: REQUEST_ID },
  },
  { name: "role.assign assigned", value: { ok: true, result: { outcome: "assigned" }, request_id: REQUEST_ID } },
  { name: "role.assign already_held", value: { ok: true, result: { outcome: "already_held" }, request_id: REQUEST_ID } },
  { name: "guild.add_member added", value: { ok: true, result: { outcome: "added" }, request_id: REQUEST_ID } },
  { name: "guild.add_member already_member", value: { ok: true, result: { outcome: "already_member" }, request_id: REQUEST_ID } },
  { name: "moderation.ban banned", value: { ok: true, result: { outcome: "banned" }, request_id: REQUEST_ID } },
  { name: "moderation.purge purged", value: { ok: true, result: { outcome: "purged", affected: 12 }, request_id: REQUEST_ID } },
  {
    name: "voice.snapshot",
    value: {
      ok: true,
      result: {
        v: 1, observed_at: "2026-11-03T10:00:00Z", total_in_voice: 1,
        rooms: [
          { channel_id: "222333444555666777", name: "synthetic-lobby", position: 0, user_limit: 5, member_ids: ["333444555666777888"], occupied_since: "2026-11-03T09:58:00Z", event_key: "synthetic-showcase" },
          { channel_id: "222333444555666778", name: "synthetic-quiet", position: 1, user_limit: 0, member_ids: [], occupied_since: null },
        ],
      },
      request_id: REQUEST_ID,
    },
  },
];

function captureLogs(t: TestContext): string[] {
  const logs: string[] = [];
  for (const method of ["log", "info", "warn", "error", "debug"] as const) {
    t.mock.method(console, method, (...args: unknown[]) => { logs.push(format(...args)); });
  }
  return logs;
}

async function observed(response: Response, logs: string[], forbidden = [PRIVATE, SECRET_SHAPED]) {
  const body = await response.text();
  const headers = JSON.stringify(Object.fromEntries(response.headers));
  for (const sentinel of forbidden) {
    assert.ok(!body.includes(sentinel), "upstream private bytes must not reach the response body");
    assert.ok(!headers.includes(sentinel), "upstream private bytes must not reach response headers");
    assert.ok(!logs.join("\n").includes(sentinel), "upstream private bytes must not reach logs");
  }
  assert.equal(response.headers.get("cache-control"), "no-store");
  return body;
}

async function assertUnavailable(response: Response, logs: string[], forbidden = [PRIVATE, SECRET_SHAPED]) {
  const body = await observed(response, logs, forbidden);
  assert.equal(response.status, 503, "unusable receiver content must fail closed, not relay");
  assert.equal(response.headers.get("content-type")?.split(";")[0], "application/json");
  assert.deepEqual(JSON.parse(body), UNAVAILABLE, "only the fixed refusal with the local request id may leave");
}

function json(value: unknown, status = 200, headers: HeadersInit = {}) {
  return Response.json(value, { status, headers });
}

async function within<T>(work: Promise<T>): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const guard = new Promise<never>((_, reject) => {
    timer = setTimeout(() => reject(new Error("relay held the caller beyond the 1000ms fixture guard")), 1000);
  });
  try { return await Promise.race([work, guard]); }
  finally { clearTimeout(timer); }
}

for (const fixture of SUCCESSES) {
  test(`${fixture.name} success relays its result shape intact`, async (t) => {
    const logs = captureLogs(t);
    const response = await relayReceiverResponse(json(fixture.value), REQUEST_ID);
    assert.equal(response.status, 200);
    assert.deepEqual(JSON.parse(await observed(response, logs)), fixture.value);
  });
}

test("success projects away private extra top-level fields without touching the result", async (t) => {
  const logs = captureLogs(t);
  const upstream = {
    ok: true, request_id: REQUEST_ID, private: PRIVATE,
    result: { message_id: "222333444555666777" },
  };
  const response = await relayReceiverResponse(json(upstream), REQUEST_ID);
  assert.equal(response.status, 200);
  assert.deepEqual(JSON.parse(await observed(response, logs)), {
    ok: true, result: { message_id: "222333444555666777" }, request_id: REQUEST_ID,
  });
});

test("settings version relays beside the result, never inside it", async (t) => {
  const logs = captureLogs(t);
  const upstream = {
    ok: true, request_id: REQUEST_ID,
    result: { key: "moderation.gates", outcome: "saved" }, version: 8,
  };
  const body = JSON.parse(await observed(
    await relayReceiverResponse(json(upstream), REQUEST_ID), logs,
  )) as Record<string, unknown>;
  assert.equal(body["version"], 8);
  assert.deepEqual(body["result"], { key: "moderation.gates", outcome: "saved" });
  assert.ok(!("version" in (body["result"] as Record<string, unknown>)));
});

for (const fixture of REFUSALS) {
  test(`receiver ${fixture.status} ${fixture.code} retains status, code and retry policy with the fixed message`, async (t) => {
    const logs = captureLogs(t);
    const expected = projectedFailure(fixture.code, fixture.retryable);
    const response = await relayReceiverResponse(
      json(wireFailure(fixture.code, fixture.retryable), fixture.status), REQUEST_ID);
    assert.equal(response.status, fixture.status);
    assert.deepEqual(JSON.parse(await observed(response, logs)), expected);
  });

  test(`receiver ${fixture.code} projects hostile text and extra fields without changing its verdict`, async (t) => {
    const logs = captureLogs(t);
    const response = await relayReceiverResponse(json({
      ok: false, request_id: REQUEST_ID, private: PRIVATE,
      error: {
        code: fixture.code, retryable: fixture.retryable,
        message: `${PRIVATE} ${SECRET_SHAPED}`, detail: PRIVATE, exception: PRIVATE,
      },
    }, fixture.status), REQUEST_ID);
    assert.equal(response.status, fixture.status);
    assert.deepEqual(
      JSON.parse(await observed(response, logs)),
      projectedFailure(fixture.code, fixture.retryable),
    );
  });
}

test("known 429 rate_limited keeps a valid retry-after and drops an invalid one", async (t) => {
  const logs = captureLogs(t);
  const valid = await relayReceiverResponse(
    json(wireFailure("rate_limited", true), 429, { "retry-after": "7" }), REQUEST_ID);
  assert.equal(valid.status, 429);
  assert.equal(valid.headers.get("retry-after"), "7");
  assert.deepEqual(
    JSON.parse(await observed(valid, logs)), projectedFailure("rate_limited", true));
  const invalid = await relayReceiverResponse(
    json(wireFailure("rate_limited", true), 429, { "retry-after": "7.5" }), REQUEST_ID);
  assert.equal(invalid.status, 429);
  assert.equal(invalid.headers.get("retry-after"), null);
  assert.deepEqual(
    JSON.parse(await observed(invalid, logs)), projectedFailure("rate_limited", true));
});

test("known failure keeps the idempotent-replay marker without trusting upstream secrets", async (t) => {
  const logs = captureLogs(t);
  const response = await relayReceiverResponse(json(wireFailure("version_conflict", false), 409, {
    "idempotent-replay": "true", "set-cookie": `session=${PRIVATE}`, "x-secret": PRIVATE,
  }), REQUEST_ID);
  assert.equal(response.status, 409);
  assert.equal(response.headers.get("idempotent-replay"), "true");
  assert.equal(response.headers.get("set-cookie"), null);
  assert.equal(response.headers.get("x-secret"), null);
  assert.deepEqual(
    JSON.parse(await observed(response, logs)), projectedFailure("version_conflict", false));
});

const INVALID_JSON = [
  { name: "empty bytes", body: "" },
  { name: "whitespace only", body: " \r\n\t" },
  { name: "truncated JSON", body: '{"ok":true,' },
  { name: "trailing private text", body: `${JSON.stringify({ ok: true, request_id: REQUEST_ID, result: {} })}${PRIVATE}` },
  { name: "null", body: "null" },
  { name: "boolean", body: "true" },
  { name: "number", body: "200" },
  { name: "private string", body: JSON.stringify(PRIVATE) },
  { name: "array", body: JSON.stringify([{ ok: true, request_id: REQUEST_ID, result: {} }]) },
  { name: "empty object", body: "{}" },
];
for (const fixture of INVALID_JSON) {
  test(`JSON ${fixture.name} is not a receiver envelope`, async (t) => {
    const logs = captureLogs(t);
    await assertUnavailable(await relayReceiverResponse(new Response(fixture.body, {
      status: 200, headers: { "content-type": "application/json" },
    }), REQUEST_ID), logs);
  });
}

test("JSON media with no body is not an empty successful envelope", async (t) => {
  const logs = captureLogs(t);
  await assertUnavailable(await relayReceiverResponse(new Response(null, {
    status: 200, headers: { "content-type": "application/json" },
  }), REQUEST_ID), logs);
});

const BAD_ENVELOPES: { name: string; status: number; value: unknown }[] = [
  { name: "missing ok", status: 200, value: { request_id: REQUEST_ID, result: {} } },
  { name: "string ok", status: 200, value: { ok: "true", request_id: REQUEST_ID, result: {} } },
  { name: "numeric ok", status: 200, value: { ok: 1, request_id: REQUEST_ID, result: {} } },
  {
    name: "success plus error", status: 200,
    value: { ok: true, request_id: REQUEST_ID, result: {}, error: projectedFailure("internal", true).error },
  },
  {
    name: "success plus null error", status: 200,
    value: { ok: true, request_id: REQUEST_ID, result: {}, error: null },
  },
  { name: "success missing result", status: 200, value: { ok: true, request_id: REQUEST_ID } },
  { name: "success with null result", status: 200, value: { ok: true, request_id: REQUEST_ID, result: null } },
  { name: "success with string result", status: 200, value: { ok: true, request_id: REQUEST_ID, result: PRIVATE } },
  { name: "success with array result", status: 200, value: { ok: true, request_id: REQUEST_ID, result: [] } },
  {
    name: "success with string version", status: 200,
    value: { ok: true, request_id: REQUEST_ID, result: {}, version: "8" },
  },
  {
    name: "success with null version", status: 200,
    value: { ok: true, request_id: REQUEST_ID, result: {}, version: null },
  },
  {
    name: "success with fractional version", status: 200,
    value: { ok: true, request_id: REQUEST_ID, result: {}, version: 8.5 },
  },
  {
    name: "success in 201", status: 201,
    value: { ok: true, request_id: REQUEST_ID, result: { message_id: "1" } },
  },
  {
    name: "success in 401", status: 401,
    value: { ok: true, request_id: REQUEST_ID, result: { message_id: "1" } },
  },
  {
    name: "success in 503", status: 503,
    value: { ok: true, request_id: REQUEST_ID, result: { message_id: "1" } },
  },
  { name: "refusal in 200", status: 200, value: wireFailure("unauthorized", false) },
  { name: "refusal in 302", status: 302, value: wireFailure("unauthorized", false) },
  { name: "wrong status for known code", status: 403, value: wireFailure("unauthorized", false) },
  { name: "known code with swapped retry policy", status: 503, value: wireFailure("busy", false) },
  {
    name: "unauthorized claiming retryable", status: 401,
    value: { ok: false, request_id: REQUEST_ID, error: { code: "unauthorized", message: rustMessage("unauthorized"), retryable: true } },
  },
  { name: "missing error", status: 401, value: { ok: false, request_id: REQUEST_ID } },
  { name: "string error", status: 401, value: { ok: false, request_id: REQUEST_ID, error: PRIVATE } },
  {
    name: "missing code", status: 401,
    value: { ok: false, request_id: REQUEST_ID, error: { message: "request refused", retryable: false } },
  },
  {
    name: "missing retry policy", status: 503,
    value: { ok: false, request_id: REQUEST_ID, error: { code: "busy", message: "request refused" } },
  },
  {
    name: "string retry policy", status: 503,
    value: { ok: false, request_id: REQUEST_ID, error: { code: "busy", message: "request refused", retryable: "true" } },
  },
  { name: "unknown private code", status: 503, value: wireFailure(PRIVATE, true) },
  {
    name: "EventSub-only payload_too_large code", status: 413,
    value: { ok: false, request_id: REQUEST_ID, error: { code: "payload_too_large", message: "request refused", retryable: false } },
  },
  {
    name: "EventSub-only unsupported_media_type code", status: 415,
    value: { ok: false, request_id: REQUEST_ID, error: { code: "unsupported_media_type", message: "request refused", retryable: false } },
  },
  {
    name: "Worker-only unavailable code from upstream", status: 503,
    value: { ok: false, request_id: OTHER_ID, error: { code: "unavailable", message: PRIVATE, retryable: true } },
  },
  { name: "inherited-name code", status: 503, value: wireFailure("toString", true) },
  { name: "overlong code", status: 503, value: wireFailure("internal".repeat(100), true) },
];
for (const fixture of BAD_ENVELOPES) {
  test(`${fixture.name} fails closed instead of inventing receiver semantics`, async (t) => {
    const logs = captureLogs(t);
    await assertUnavailable(
      await relayReceiverResponse(json(fixture.value, fixture.status), REQUEST_ID),
      logs, fixture.name.includes("OTHER") ? [PRIVATE, SECRET_SHAPED, OTHER_ID] : [PRIVATE, SECRET_SHAPED]);
  });
}

const BAD_IDS: { name: string; value: unknown }[] = [
  { name: "absent", value: undefined },
  { name: "null", value: null },
  { name: "numeric", value: 123 },
  { name: "empty", value: "" },
  { name: "short", value: REQUEST_ID.slice(1) },
  { name: "long", value: `${REQUEST_ID}0` },
  { name: "lowercase", value: REQUEST_ID.toLowerCase() },
  { name: "excluded Crockford character", value: `${REQUEST_ID.slice(0, -1)}I` },
  { name: "control character", value: `${REQUEST_ID.slice(0, -1)}\n` },
  { name: "non-ASCII character", value: `${REQUEST_ID.slice(0, -1)}é` },
  { name: "private text", value: PRIVATE },
  { name: "valid but mismatched", value: OTHER_ID },
];
for (const fixture of BAD_IDS) {
  for (const ok of [true, false]) {
    test(`${ok ? "success" : "refusal"} with ${fixture.name} receiver id cannot echo it`, async (t) => {
      const logs = captureLogs(t);
      const value = ok
        ? { ok: true, request_id: fixture.value, result: { message_id: "1" } }
        : { ok: false, request_id: fixture.value, error: { code: "unauthorized", message: rustMessage("unauthorized"), retryable: false } };
      await assertUnavailable(
        await relayReceiverResponse(json(value, ok ? 200 : 401), REQUEST_ID), logs,
        fixture.value === OTHER_ID ? [PRIVATE, SECRET_SHAPED, OTHER_ID] : [PRIVATE, SECRET_SHAPED]);
    });
  }
}

test("correlation accepts the actual Crockford contract, not a stricter ULID first-character rule", async (t) => {
  const logs = captureLogs(t);
  const id = "Z".repeat(26);
  assert.ok(isRequestId(id));
  const value = { ok: true, request_id: id, result: { message_id: "1" } };
  const response = await relayReceiverResponse(json(value), id);
  assert.equal(response.status, 200);
  assert.deepEqual(JSON.parse(await observed(response, logs)), value);
});

test("valid JSON split across chunks relays only after the full object arrives", async (t) => {
  const logs = captureLogs(t);
  const full = JSON.stringify(SUCCESSES[0]!.value);
  const mid = Math.floor(full.length / 2);
  let pulls = 0;
  const stream = new ReadableStream<Uint8Array>({
    pull(controller) {
      const chunk = [full.slice(0, mid), full.slice(mid)][pulls++];
      if (chunk !== undefined) controller.enqueue(encoder.encode(chunk));
      else controller.close();
    },
  }, { highWaterMark: 0 });
  const response = await relayReceiverResponse(new Response(stream, {
    headers: { "content-type": "application/json" },
  }), REQUEST_ID);
  assert.equal(response.status, 200);
  assert.deepEqual(JSON.parse(await observed(response, logs)), SUCCESSES[0]!.value);
});

test("valid envelope at the existing 65536-byte cap is still admitted", async (t) => {
  const logs = captureLogs(t);
  const body = JSON.stringify(SUCCESSES[9]!.value);
  assert.ok(body.length < MAX_RESPONSE_BYTES);
  const response = await relayReceiverResponse(new Response(
    body + " ".repeat(MAX_RESPONSE_BYTES - body.length),
    { headers: { "content-type": "application/json" } },
  ), REQUEST_ID);
  assert.equal(response.status, 200);
  assert.deepEqual(JSON.parse(await observed(response, logs)), SUCCESSES[9]!.value);
});

function chunked(chunks: Uint8Array[], onCancel: () => unknown = () => {}) {
  let pulls = 0;
  const stream = new ReadableStream<Uint8Array>({
    pull(controller) {
      const chunk = chunks[pulls++];
      if (chunk) controller.enqueue(chunk);
      else controller.close();
    },
    cancel: onCancel,
  }, { highWaterMark: 0 });
  return { stream, pulls: () => pulls };
}

test("over-cap body cancels incrementally without draining its tail", async (t) => {
  const logs = captureLogs(t);
  const first = encoder.encode(JSON.stringify(SUCCESSES[0]!.value).padEnd(MAX_RESPONSE_BYTES, " "));
  let cancelled = 0;
  const input = chunked([first, encoder.encode("x"), encoder.encode(PRIVATE)], () => {
    cancelled++;
    return new Promise<void>(() => {});
  });
  const response = await within(relayReceiverResponse(new Response(input.stream, {
    headers: { "content-type": "application/json" },
  }), REQUEST_ID));
  await assertUnavailable(response, logs);
  assert.equal(input.pulls(), 2, "no tail read after crossing the byte cap");
  assert.equal(cancelled, 1, "cancellation is attempted but its never-settling promise is not awaited");
});

test("wrong media cancels without reading even when cancellation never settles", async (t) => {
  const logs = captureLogs(t);
  let cancelled = 0;
  const input = chunked([encoder.encode(PRIVATE)], () => { cancelled++; return new Promise<void>(() => {}); });
  const response = await within(relayReceiverResponse(new Response(input.stream, {
    status: 500, headers: { "content-type": "text/html" },
  }), REQUEST_ID));
  await assertUnavailable(response, logs);
  assert.equal(input.pulls(), 0);
  assert.equal(cancelled, 1);
});

for (const failure of ["throw", "reject"] as const) {
  test(`cancel ${failure} never escapes as private text or an unhandled rejection`, async (t) => {
    const logs = captureLogs(t);
    const input = chunked([encoder.encode(PRIVATE)], () => {
      if (failure === "throw") throw new Error(PRIVATE);
      return Promise.reject(new Error(PRIVATE));
    });
    await assertUnavailable(await within(relayReceiverResponse(new Response(input.stream, {
      status: 500, headers: { "content-type": "text/html" },
    }), REQUEST_ID)), logs);
    assert.equal(input.pulls(), 0);
    await new Promise<void>((resolve) => setImmediate(resolve));
    assert.ok(!logs.join("\n").includes(PRIVATE));
  });
}

test("a stream error discards a valid-looking prefix and its private exception", async (t) => {
  const logs = captureLogs(t);
  let pulls = 0;
  const stream = new ReadableStream<Uint8Array>({
    pull(controller) {
      if (pulls++ === 0) controller.enqueue(encoder.encode(JSON.stringify(SUCCESSES[0]!.value)));
      else controller.error(new Error(PRIVATE));
    },
  }, { highWaterMark: 0 });
  const response = await relayReceiverResponse(new Response(stream, {
    headers: { "content-type": "application/json" },
  }), REQUEST_ID);
  await assertUnavailable(response, logs);
  await new Promise<void>((resolve) => setImmediate(resolve));
  assert.ok(!logs.join("\n").includes(PRIVATE));
});

test("an already-aborted receiver deadline settles the caller without relaying", async (t) => {
  const logs = captureLogs(t);
  const response = await within(relayReceiverResponse(
    json(SUCCESSES[0]!.value), REQUEST_ID, AbortSignal.abort()));
  await assertUnavailable(response, logs);
});

test("relayed success keeps only safe headers and locally stamps security headers", async (t) => {
  const logs = captureLogs(t);
  const response = await relayReceiverResponse(new Response(JSON.stringify(SUCCESSES[0]!.value), {
    status: 200, headers: {
      "content-type": "application/json", "cache-control": "public, max-age=3600",
      "idempotent-replay": "true", "retry-after": "7",
      "set-cookie": `private=${PRIVATE}`, location: `https://example.invalid/${PRIVATE}`,
      "x-private": PRIVATE, "content-length": "9999",
      "x-content-type-options": PRIVATE, "referrer-policy": PRIVATE, "x-frame-options": PRIVATE,
    },
  }), REQUEST_ID);
  await observed(response, logs);
  assert.equal(response.status, 200);
  assert.equal(response.headers.get("idempotent-replay"), "true");
  assert.equal(response.headers.get("retry-after"), "7");
  for (const name of ["set-cookie", "location", "x-private", "content-length"]) {
    assert.equal(response.headers.get(name), null, `${name} is not allowlisted`);
  }
  assert.equal(response.headers.get("x-content-type-options"), "nosniff");
  assert.equal(response.headers.get("referrer-policy"), "no-referrer");
  assert.equal(response.headers.get("x-frame-options"), "DENY");
});

test("fixed response-boundary refusal retains locally chosen security headers", async (t) => {
  const logs = captureLogs(t);
  const response = await relayReceiverResponse(new Response(PRIVATE, {
    status: 500, headers: { "content-type": "text/html", "x-frame-options": PRIVATE },
  }), REQUEST_ID);
  await assertUnavailable(response, logs);
  assert.equal(response.headers.get("x-content-type-options"), "nosniff");
  assert.equal(response.headers.get("referrer-policy"), "no-referrer");
  assert.equal(response.headers.get("x-frame-options"), "DENY");
});

test("refusal logs carry only scalar fields, never upstream text", async (t) => {
  const logs = captureLogs(t);
  await relayReceiverResponse(json({
    ok: false, request_id: OTHER_ID,
    error: { code: PRIVATE, message: `${PRIVATE} ${SECRET_SHAPED}`, retryable: true },
  }, 503), REQUEST_ID);
  const ingress = logs.filter((line) => line.includes("internal_actions_ingress"));
  assert.ok(ingress.length >= 1, "refusals are logged");
  for (const line of ingress) {
    const record = JSON.parse(line) as Record<string, unknown>;
    assert.deepEqual(Object.keys(record).sort(),
      ["error_class", "event", "log_url", "release", "request_id", "status"]);
    assert.equal(record["request_id"], REQUEST_ID);
  }
  assert.ok(logs.every((line) => !line.includes(PRIVATE) && !line.includes(SECRET_SHAPED)));
});

async function routeHarness(t: TestContext) {
  const logs = captureLogs(t);
  resetIngressLimits();
  t.after(() => resetIngressLimits());
  const database = new DatabaseSync(":memory:");
  t.after(() => database.close());
  const id = "synthetic-response-contract-deployment";
  const values = new Map<string, unknown>([[OWNER_KEY, {
    deploymentId: id, epoch: 1, phase: "active", actor: "fixture-operator",
    timestamp: "2026-10-01T00:00:00.000Z", oldEpoch: 0, oldDeploymentId: null,
  }]]);
  const gates: Promise<unknown>[] = [];
  const ctx = {
    exports: { ContainerProxy: () => ({ fetch() { throw new Error("unexpected outbound request"); } }) },
    id: { toString: () => "synthetic-response-contract-do" },
    container: {
      running: true, start() {}, async destroy() {}, monitor: () => new Promise<void>(() => {}),
      getTcpPort() { throw new Error("fixture must not contact TCP"); },
    },
    storage: {
      get: async (key: string) => values.get(key),
      put: async (key: string | Record<string, unknown>, value?: unknown) => {
        if (typeof key === "string") values.set(key, value);
        else for (const [k, v] of Object.entries(key)) values.set(k, v);
      },
      delete: async (key: string) => values.delete(key),
      kv: { get: (key: string) => values.get(key), put: (key: string, value: unknown) => { values.set(key, value); }, delete: (key: string) => values.delete(key) },
      sql: { exec: (query: string, ...bindings: (string | number | null)[]) => database.prepare(query).all(...bindings) },
      setAlarm: async () => {}, deleteAlarm: async () => {}, sync: async () => {},
    },
    blockConcurrencyWhile<T>(callback: () => Promise<T>) { const promise = callback(); gates.push(promise); return promise; },
  };
  const keys = `web-staging:${randomBytes(32).toString("hex")}`;
  const env = {
    CF_VERSION_METADATA: { id }, INTERNAL_ACTIONS_INGRESS: "1", TWO_INTERNAL_ACTIONS: "1",
    TWO_INTERNAL_CALLERS: "web-staging:website-staging",
    TWO_INTERNAL_CHANNEL_KEYS: "smoke-throwaway:222333444555666777",
    TWO_INTERNAL_KEYS: keys,
  } as unknown as Env;
  const bot = new TwoBotContainer(ctx as unknown as DurableObjectState<{}>, env);
  await Promise.all(gates);
  env.TWO_BOT = { getByName: () => bot } as unknown as Env["TWO_BOT"];
  const request = () => new Request(`https://worker.invalid${ACTIONS_PATH}`, {
    method: "POST", body: '{"action":"announcement.post","channel":"smoke-throwaway"}',
    headers: {
      [DEPLOYMENT_HEADER]: id, "x-request-id": REQUEST_ID, "cf-connecting-ip": "192.0.2.171",
      "content-type": "application/json", "x-two-key-id": "web-staging",
      "x-two-timestamp": "1790000000", "x-two-nonce": "synthetic-nonce-0001",
      "x-two-signature": `sha256=${"a".repeat(64)}`,
    },
  });
  return { bot, logs, request, edge: () => worker.fetch(request(), env, {} as ExecutionContext) };
}

for (const route of ["DO", "edge"] as const) {
  test(`${route} route projects the receiver failure message, not only the standalone helper`, async (t) => {
    const h = await routeHarness(t);
    t.mock.method(h.bot, "containerFetch", async () => json({
      ok: false, request_id: REQUEST_ID, private: PRIVATE,
      error: {
        code: "discord_rejected", retryable: false,
        message: `${PRIVATE} ${SECRET_SHAPED}`, detail: PRIVATE,
      },
    }, 422));
    const response = await (route === "DO" ? h.bot.fetch(h.request()) : h.edge());
    assert.equal(response.status, 422);
    assert.deepEqual(
      JSON.parse(await observed(response, h.logs)), projectedFailure("discord_rejected", false));
  });

  test(`${route} route refuses a foreign receiver correlation instead of echoing it`, async (t) => {
    const h = await routeHarness(t);
    t.mock.method(h.bot, "containerFetch", async () => json(
      { ok: true, request_id: OTHER_ID, result: { message_id: "1" } }));
    const response = await (route === "DO" ? h.bot.fetch(h.request()) : h.edge());
    await assertUnavailable(response, h.logs, [PRIVATE, SECRET_SHAPED, OTHER_ID]);
  });

  test(`${route} route preserves a versioned settings success end to end`, async (t) => {
    const h = await routeHarness(t);
    const success = SUCCESSES.find((s) => s.name === "settings.set saved")!.value;
    t.mock.method(h.bot, "containerFetch", async () => json(success));
    const response = await (route === "DO" ? h.bot.fetch(h.request()) : h.edge());
    assert.equal(response.status, 200);
    assert.deepEqual(JSON.parse(await observed(response, h.logs)), success);
  });
}

test("DO forwards to the fixed receiver port exactly once per request", async (t) => {
  const h = await routeHarness(t);
  const calls: unknown[] = [];
  t.mock.method(h.bot, "containerFetch", (input: unknown, port?: unknown) => {
    calls.push(port);
    assert.equal(port, RECEIVER_PORT);
    return Promise.resolve(json(SUCCESSES[0]!.value));
  });
  const response = await h.bot.fetch(h.request());
  assert.equal(response.status, 200);
  assert.deepEqual(JSON.parse(await observed(response, h.logs)), SUCCESSES[0]!.value);
  assert.equal(calls.length, 1, "exactly one container fetch: never retry a signed action");
});
