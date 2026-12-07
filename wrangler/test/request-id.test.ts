/**
 * End-to-end correlation id: the Worker stamps `x-request-id`, the Durable
 * Object forwards it, and the container honors it when it has a generated
 * shape. All fixtures are synthetic; nothing is contacted.
 * Run: node --import ./test/cloudflare-loader.mjs --test test/request-id.test.ts
 */
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import {
  REQUEST_ID_HEADER,
  REQUEST_ID_LEN,
  ensureRequestId,
  isRequestId,
  newRequestId,
} from "../src/request-id.ts";
import { withRequestId } from "../src/worker-request-id.ts";

// Hand-built 26-char Crockford fixture (no I/L/O/U, no lowercase).
const FIXTURE = "01ARZ3NDEKTSV4RRFFQ69G5FAV";

test("header name and length match the container contract", () => {
  assert.equal(REQUEST_ID_HEADER, "x-request-id");
  assert.equal(REQUEST_ID_LEN, 26);
  assert.equal(FIXTURE.length, 26);
  assert.ok(isRequestId(FIXTURE));
});

test("generated ids are valid, deterministic and time-ordered", () => {
  const rand = new Uint8Array(16).fill(7);
  const id = newRequestId(1_720_000_000_000, rand);
  assert.equal(id, newRequestId(1_720_000_000_000, rand));
  assert.ok(isRequestId(id));
  assert.ok(newRequestId(1_720_000_000_001, rand) > id);
  const minted = newRequestId();
  assert.ok(isRequestId(minted));
  assert.notEqual(minted, newRequestId());
});

test("only generated shapes are honored", () => {
  assert.equal(ensureRequestId(FIXTURE), FIXTURE);
  for (const bad of [
    null,
    "",
    "short",
    "01ARZ3NDEKTSV4RRFFQ69G5FAV!", // 26 chars but `!` is outside the alphabet
    "01arz3ndektsv4rrffq69g5fav", // lowercase is never generated
    "01ARZ3NDEKTSV4RRFFQ69G5FAI", // `I` is excluded from Crockford
    `${FIXTURE}X`, // 27 chars
    "Bearer synthetic-token-value",
    "https://user:synthetic-secret@example.invalid/",
  ]) {
    const minted = ensureRequestId(bad);
    assert.ok(isRequestId(minted), `${bad} must mint a fresh id`);
    assert.notEqual(minted, bad);
  }
});

test("the Worker boundary stamps an immutable redirect without pulling or replacing the request body", async () => {
  let pulls = 0;
  const request = new Request("https://worker.invalid", {
    method: "POST",
    duplex: "half",
    headers: { "cf-ray": "a64b7cd79d36947c-LHR", [REQUEST_ID_HEADER]: "untrusted value" },
    body: new ReadableStream({ pull() { pulls++; } }, { highWaterMark: 0 }),
  } as RequestInit);
  const id = "RAY0000000A64B7CD79D36947C";
  const attributes: Array<[string, string]> = [];
  const tracing = { getActiveSpan: () => ({ setAttribute: (key: string, value: string) => attributes.push([key, value]) }) } as unknown as Tracing;
  const response = await withRequestId(request, (incoming, requestId) => {
    assert.equal(incoming, request);
    assert.equal(requestId, id);
    return Response.redirect("https://worker.invalid/destination", 302);
  }, { tracing });
  assert.equal(pulls, 0);
  assert.equal(response.status, 302);
  assert.equal(response.headers.get("location"), "https://worker.invalid/destination");
  assert.equal(response.headers.get(REQUEST_ID_HEADER), id);
  assert.deepEqual(attributes, [["request_id", id]]);
  assert.ok(isRequestId(id));
});

test("unexpected Worker failures expose the request id and keep exception details out of logs", async (t) => {
  const logs = t.mock.method(console, "error", () => {});
  const request = new Request("https://worker.invalid", { headers: { [REQUEST_ID_HEADER]: FIXTURE } });
  const response = await withRequestId(request, () => { throw new TypeError("sensitive detail"); });
  assert.equal(response.status, 500);
  assert.equal(response.headers.get(REQUEST_ID_HEADER), FIXTURE);
  assert.equal(await response.text(), `internal server error\nRef: ${FIXTURE}\n`);
  assert.deepEqual(logs.mock.calls.map((call) => call.arguments), [
    [JSON.stringify({ event: "worker_request_failed", request_id: FIXTURE, error_class: "type_error" })],
  ]);
  const head = await withRequestId(new Request(request, { method: "HEAD" }), () => { throw new Error(); });
  assert.equal(head.status, 500);
  assert.equal(head.headers.get(REQUEST_ID_HEADER), FIXTURE);
  assert.equal(head.body, null);
});

test("small plain-text GET errors show the response id; machine, large and referenced bodies stay untouched", async () => {
  const get = (handle: () => Response, method = "GET") =>
    withRequestId(new Request("https://worker.invalid", { method, headers: { [REQUEST_ID_HEADER]: FIXTURE } }), handle);
  const shown = await get(() => new Response("not found", { status: 404, headers: { "content-length": "9", "retry-after": "3" } }));
  assert.equal(await shown.text(), `not found\nRef: ${FIXTURE}\n`);
  assert.equal(shown.status, 404);
  assert.equal(shown.headers.get(REQUEST_ID_HEADER), FIXTURE);
  assert.equal(shown.headers.get("retry-after"), "3");
  assert.equal(shown.headers.get("content-length"), null);
  const already = `slow down\nRef: ${FIXTURE}\n`;
  assert.equal(await (await get(() => new Response(already, { status: 429 }))).text(), already);
  const large = "x".repeat(2048);
  assert.equal(await (await get(() => new Response(large, { status: 500 }))).text(), large);
  assert.equal(await (await get(() => new Response("ok", { status: 200 }))).text(), "ok");
  const json = '{"error":"unauthorized"}';
  const typed = await get(() => Response.json(JSON.parse(json), { status: 401 }));
  assert.deepEqual(await typed.json(), { error: "unauthorized" });
  assert.equal(await (await get(() => new Response("not found", { status: 404 }), "HEAD")).text(), "not found");
  const post = await withRequestId(new Request("https://worker.invalid", { method: "POST", body: "{}" }),
    () => new Response("unauthorized", { status: 401 }));
  assert.equal(await post.text(), "unauthorized");
  assert.ok(isRequestId(post.headers.get(REQUEST_ID_HEADER) ?? ""));
});

test("trace annotation failure does not change the HTTP response", async () => {
  const ctx = { get tracing(): Tracing { throw new Error("trace unavailable"); } };
  const request = new Request("https://worker.invalid", { headers: { [REQUEST_ID_HEADER]: FIXTURE } });
  const response = await withRequestId(request, () => new Response("handled"), ctx);
  assert.equal(response.status, 200);
  assert.equal(response.headers.get(REQUEST_ID_HEADER), FIXTURE);
  assert.equal(await response.text(), "handled");
});

test("contract matches the Rust core (drift guard)", () => {
  const core = readFileSync(
    fileURLToPath(new URL("../../crates/core/src/internal_actions.rs", import.meta.url)),
    "utf8",
  );
  assert.ok(
    core.includes('pub const REQUEST_ID_HEADER: &str = "x-request-id"'),
    "Rust header name drifted",
  );
  assert.ok(
    core.includes("b\"0123456789ABCDEFGHJKMNPQRSTVWXYZ\""),
    "Rust alphabet drifted",
  );
  assert.ok(
    core.includes("pub const REQUEST_ID_LEN: usize = 26"),
    "Rust length drifted",
  );
});
