import { TokenBuckets } from "./redirect.ts";
import { LOG_QUERY_URL } from "./alert-rules.ts";
import { UNKNOWN_RELEASE, normalizeRelease } from "./error-events.ts";
import { REQUEST_ID_HEADER, ensureRequestId, isRequestId, newRequestId } from "./request-id.ts";
import { applySecurityHeaders, withSecurityHeaders } from "./security-headers.ts";

export const ACTIONS_PATH = "/internal/actions";
export const RECEIVER_PORT = 8091;
/**
 * TOG-16851: the Containers port check and `containerFetch` cannot reach a
 * loopback-only socket inside the Container, so the receiver listens on all interfaces.
 */
// The Containers port check and `containerFetch` cannot reach a loopback-only
// socket inside the Container, so the receiver listens on all interfaces.
export const RECEIVER_BIND = `0.0.0.0:${RECEIVER_PORT}`;
export const CONTAINER_MARKER = "TWO_INTERNAL_CONTAINER";
export const CONTAINER_MARKER_VALUE = "1";

export const MAX_BODY_BYTES = 2 * 1024 * 1024;
export const BODY_TIMEOUT_MS = 5_000;
export const REQUEST_TIMEOUT_MS = 20_000;
/** Worker to object only: when the caller gets its timeout, in epoch milliseconds. */
export const FORWARDING_DEADLINE_HEADER = "x-two-forwarding-deadline";
/** Object to Worker only: this 503 is the shared deadline, which the Worker answers as a timeout. */
export const FORWARDING_TIMEOUT_HEADER = "x-two-forwarding-timeout";
export const LIVE_SNAPSHOT_TIMEOUT_MS = 2_250;
export const LIVE_SNAPSHOT_DISPATCH_HEADER = "x-two-live-snapshot";
export const MAX_IN_FLIGHT = 8;
export const MAX_RESPONSE_BYTES = 64 * 1024;

export interface IngressEnv {
  INTERNAL_ACTIONS_INGRESS?: string;
  TWO_INTERNAL_ACTIONS?: string;
  TWO_DEPLOY_ENV?: string;
  INTERNAL_ACTIONS_WEB_JOBS_KEY_ID?: string;
  TWO_INTERNAL_WEB_JOBS_SECRET?: string;
}

export function webJobsSigning(env: IngressEnv): { keyId: string; secret: string } | undefined {
  const keyId = env.INTERNAL_ACTIONS_WEB_JOBS_KEY_ID;
  const secret = env.TWO_INTERNAL_WEB_JOBS_SECRET;
  if (keyId && keyId.length <= 128 && !/[^a-zA-Z0-9._-]/.test(keyId) &&
      secret?.length === 64 && !/[^0-9a-f]/.test(secret)) {
    return { keyId, secret };
  }
}

function legacyReceiverEnabled(env: IngressEnv): boolean {
  return env.TWO_INTERNAL_ACTIONS === "1" &&
    (env.INTERNAL_ACTIONS_WEB_JOBS_KEY_ID === undefined || env.TWO_DEPLOY_ENV === "staging");
}

export function receiverEnabled(env: IngressEnv): boolean {
  return webJobsSigning(env) !== undefined || legacyReceiverEnabled(env);
}

export function ingressEnabled(env: IngressEnv): boolean {
  return webJobsSigning(env) !== undefined ||
    (env.INTERNAL_ACTIONS_INGRESS === "1" && legacyReceiverEnabled(env));
}

// Every value must be one printable-ASCII token without commas, so a duplicated header
// (which Headers joins with ", ") or an injected list never reaches the receiver's singleton check.
export const SIGNING_HEADERS = [
  ["x-two-key-id", 128],
  ["x-two-timestamp", 15],
  ["x-two-nonce", 32],
  ["x-two-signature", 71],
] as const;
export const IDEMPOTENCY_HEADER = ["idempotency-key", 200] as const;
export const CONTENT_TYPE_MAX_BYTES = 128;
const HEADER_VALUE = /^[\x21-\x2b\x2d-\x7e]+$/;
const CONTENT_TYPES = ["application/json", "application/json; charset=utf-8"];

const actionsBuckets = new TokenBuckets({ capacity: 20, refillPerSecond: 1 });
let inFlight = 0;

export function resetIngressLimits(): void {
  inFlight = 0;
}

export function notFound(): Response {
  return new Response("not found", { status: 404, headers: withSecurityHeaders() });
}

export function envelope(
  status: number,
  code: string,
  retryable: boolean,
  headers: Record<string, string> = {},
  requestId: string = newRequestId(),
): Response {
  const hardened = new Headers({ "cache-control": "no-store", ...headers });
  applySecurityHeaders(hardened);
  return Response.json(
    {
      ok: false,
      request_id: requestId,
      error: { code, message: "request refused", retryable },
    },
    { status, headers: hardened },
  );
}

function refuse(
  status: number,
  code: string,
  retryable: boolean,
  headers?: Record<string, string>,
  requestId: string = newRequestId(),
  release: unknown = UNKNOWN_RELEASE,
): Response {
  console.warn(JSON.stringify({
    event: "internal_actions_ingress",
    status,
    error_class: code,
    request_id: requestId,
    release: normalizeRelease(release),
    log_url: LOG_QUERY_URL,
  }));
  return envelope(status, code, retryable, headers, requestId);
}

export function isActionsRequest(request: Request): boolean {
  if (request.method !== "POST") return false;
  const url = new URL(request.url);
  return url.pathname === ACTIONS_PATH && url.search === "" && !request.url.includes("?");
}

export function allowlistedHeaders(
  source: Headers,
  requestId: string = ensureRequestId(source.get(REQUEST_ID_HEADER)),
  release: unknown = UNKNOWN_RELEASE,
  requiredKeyId?: string,
): { headers: Headers } | { refusal: Response } {
  const media = source.get("content-type");
  if (
    media === null || media.length > CONTENT_TYPE_MAX_BYTES || !CONTENT_TYPES.includes(media.toLowerCase()) ||
    source.has("content-encoding")
  ) {
    return { refusal: refuse(415, "unsupported_media_type", false, undefined, requestId, release) };
  }
  const headers = new Headers({ "content-type": media });
  for (const [name, max] of SIGNING_HEADERS) {
    const value = source.get(name);
    if (value === null || value === "") return { refusal: refuse(401, "unauthorized", false, undefined, requestId, release) };
    if (value.length > max || !HEADER_VALUE.test(value)) {
      return { refusal: refuse(400, "malformed", false, undefined, requestId, release) };
    }
    headers.set(name, value);
  }
  if (requiredKeyId !== undefined && headers.get("x-two-key-id") !== requiredKeyId) {
    return { refusal: refuse(401, "unauthorized", false, undefined, requestId, release) };
  }
  const [name, max] = IDEMPOTENCY_HEADER;
  const key = source.get(name);
  if (key !== null) {
    if (key.length > max || !HEADER_VALUE.test(key)) return { refusal: refuse(400, "malformed", false, undefined, requestId, release) };
    headers.set(name, key);
  }
  headers.set(REQUEST_ID_HEADER, requestId);
  return { headers };
}

export type BodyRead = { bytes: Uint8Array } | { refusal: Response };

export async function readBody(
  request: Request,
  requestId: string = ensureRequestId(request.headers.get(REQUEST_ID_HEADER)),
  release: unknown = UNKNOWN_RELEASE,
  signal?: AbortSignal,
): Promise<BodyRead> {
  const declared = request.headers.get("content-length");
  if (declared !== null) {
    if (!/^\d{1,10}$/.test(declared)) return { refusal: refuse(400, "malformed", false, undefined, requestId, release) };
    if (Number(declared) > MAX_BODY_BYTES) return { refusal: refuse(413, "payload_too_large", false, undefined, requestId, release) };
  }
  if (request.body === null) return { refusal: refuse(400, "malformed", false, undefined, requestId, release) };
  const reader = request.body.getReader();
  const chunks: Uint8Array[] = [];
  let total = 0;
  let timer: ReturnType<typeof setTimeout> | undefined;
  const timeout = new Promise<"timeout">((resolve) => {
    timer = setTimeout(() => resolve("timeout"), BODY_TIMEOUT_MS);
  });
  try {
    for (;;) {
      signal?.throwIfAborted();
      const step = await boundRead(Promise.race([reader.read(), timeout]), signal);
      if (step === "timeout") {
        void reader.cancel().catch(() => {});
        return { refusal: refuse(408, "request_timeout", true, undefined, requestId, release) };
      }
      if (step.done) break;
      total += step.value.byteLength;
      if (total > MAX_BODY_BYTES) {
        void reader.cancel().catch(() => {});
        return { refusal: refuse(413, "payload_too_large", false, undefined, requestId, release) };
      }
      chunks.push(step.value);
    }
  } catch {
    if (signal?.aborted) {
      releaseReader(reader);
      return { refusal: refuse(408, "request_timeout", true, undefined, requestId, release) };
    }
    return { refusal: refuse(400, "malformed", false, undefined, requestId, release) };
  } finally {
    clearTimeout(timer);
  }
  if (total === 0) return { refusal: refuse(400, "malformed", false, undefined, requestId, release) };
  const bytes = new Uint8Array(total);
  let offset = 0;
  for (const chunk of chunks) {
    bytes.set(chunk, offset);
    offset += chunk.byteLength;
  }
  return { bytes };
}

export function forwardRequest(
  url: string,
  headers: Headers,
  bytes: Uint8Array,
  signal?: AbortSignal,
): Request {
  return new Request(url, { method: "POST", headers, body: bytes, ...(signal ? { signal } : {}) });
}

function isLiveSnapshotAction(bytes: Uint8Array): boolean {
  try {
    const value: unknown = JSON.parse(new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(bytes));
    return isJsonObject(value) && value["action"] === "live.snapshot";
  } catch {
    return false;
  }
}

export async function handleActionsIngress(
  request: Request,
  clientKey: string,
  forward: (sanitized: Request) => Promise<Response>,
  release: unknown = UNKNOWN_RELEASE,
  snapshotKeyId?: string,
  requiredKeyId?: string,
  requestId: string = ensureRequestId(request.headers.get(REQUEST_ID_HEADER)),
): Promise<Response> {
  if (!isActionsRequest(request)) return notFound();
  const started = performance.now();
  const verdict = actionsBuckets.take(clientKey);
  if (!verdict.allowed) {
    return refuse(429, "rate_limited", true, { "retry-after": String(verdict.retryAfter) }, requestId, release);
  }
  const checked = allowlistedHeaders(request.headers, requestId, release, requiredKeyId);
  if ("refusal" in checked) return checked.refusal;
  if (inFlight >= MAX_IN_FLIGHT) return refuse(429, "rate_limited", true, { "retry-after": "1" }, requestId, release);
  inFlight++;
  let forwardPromise: Promise<Response> | undefined;
  try {
    const snapshotIntake = checked.headers.get("x-two-key-id") === snapshotKeyId
      ? AbortSignal.any([request.signal, AbortSignal.timeout(LIVE_SNAPSHOT_TIMEOUT_MS)])
      : undefined;
    const body = await readBody(request, requestId, release, snapshotIntake);
    if ("refusal" in body) return body.refusal;
    const snapshot = isLiveSnapshotAction(body.bytes);
    const remaining = snapshot
      ? Math.ceil(LIVE_SNAPSHOT_TIMEOUT_MS - (performance.now() - started))
      : REQUEST_TIMEOUT_MS;
    if (remaining <= 0) return refuse(504, "upstream_timeout", true, undefined, requestId, release);
    const timeoutSignal = AbortSignal.timeout(remaining);
    const abortController = new AbortController();
    const abortOrphan = (): void => {
      try {
        abortController.abort();
      } catch {
      }
    };
    if (timeoutSignal.aborted) abortOrphan();
    else timeoutSignal.addEventListener("abort", abortOrphan, { once: true });
    const signal = AbortSignal.any([timeoutSignal, abortController.signal]);
    const sanitized = forwardRequest(
      `https://worker.invalid${ACTIONS_PATH}`,
      checked.headers,
      body.bytes,
      signal,
    );
    sanitized.headers.set(FORWARDING_DEADLINE_HEADER, String(Date.now() + remaining));
    if (snapshot) sanitized.headers.set(LIVE_SNAPSHOT_DISPATCH_HEADER, "1");
    try {
      forwardPromise = forward(sanitized);
    } catch {
      return refuse(503, "unavailable", true, undefined, requestId, release);
    }
    void forwardPromise.then(
      () => {
        inFlight--;
      },
      () => {
        inFlight--;
      },
    );
    let timer: ReturnType<typeof setTimeout> | undefined;
    const deadline = new Promise<"timeout">((resolve) => {
        timer = setTimeout(() => resolve("timeout"), remaining);
    });
    try {
      const upstream = await Promise.race([forwardPromise, deadline]);
      // The snapshot relay shares this deadline and can answer it first, also while it reads the body.
      if (upstream === "timeout" || upstream.headers.has(FORWARDING_TIMEOUT_HEADER) ||
        (snapshot && (upstream.status === 504 || upstream.status === 408))) {
        abortOrphan();
        return refuse(504, "upstream_timeout", true, undefined, requestId, release);
      }
      return upstream;
    } catch {
      if (signal.aborted) return refuse(504, "upstream_timeout", true, undefined, requestId, release);
      return refuse(503, "unavailable", true, undefined, requestId, release);
    } finally {
      clearTimeout(timer);
      timeoutSignal.removeEventListener("abort", abortOrphan);
    }
  } finally {
    if (forwardPromise === undefined) inFlight--;
  }
}

const RELAYED_RESPONSE_HEADERS = ["content-type", "idempotent-replay", "retry-after"];

/** The request may have waited for the object since the Worker set its deadline. */
export function callerDeadline(request: Request, budget: number): number {
  return Math.min(Number(request.headers.get(FORWARDING_DEADLINE_HEADER)) || Infinity, Date.now() + budget);
}

/**
 * Aborts at `deadline`. Call it inside the ownership gate: a timer made before
 * the gate opens cannot fire until the gate closes.
 */
export function remainingTime(deadline: number): AbortSignal {
  return AbortSignal.timeout(Math.max(0, deadline - Date.now()));
}

export function boundRead<T>(work: Promise<T>, signal?: AbortSignal): Promise<T> {
  if (!signal) return work;
  let onAbort = () => {};
  const aborted = new Promise<never>((_, reject) => {
    onAbort = () => reject(new Error("receiver deadline exceeded"));
    signal.addEventListener("abort", onAbort, { once: true });
    if (signal.aborted) onAbort();
  });
  return Promise.race([work, aborted]).finally(() => {
    signal.removeEventListener("abort", onAbort);
  });
}

export function releaseUpstream(upstream: Response): void {
  if (!upstream.body) return;
  try {
    void upstream.body.cancel().catch(() => {});
  } catch {
  }
}

function releaseReader(reader: ReadableStreamDefaultReader<Uint8Array>): void {
  try {
    void reader.cancel().catch(() => {});
  } catch {
  }
  try {
    reader.releaseLock();
  } catch {
    // Ignore: a pending read may still hold the lock; it settles on its own.
  }
}

const RECEIVER_REFUSALS: ReadonlyMap<string, { status: number; retryable: boolean }> = new Map([
  ["malformed", { status: 400, retryable: false }],
  ["unauthorized", { status: 401, retryable: false }],
  ["stale_request", { status: 401, retryable: false }],
  ["action_not_allowed", { status: 403, retryable: false }],
  ["not_found", { status: 404, retryable: false }],
  ["method_not_allowed", { status: 405, retryable: false }],
  ["request_timeout", { status: 408, retryable: true }],
  ["replayed", { status: 409, retryable: false }],
  ["version_conflict", { status: 409, retryable: false }],
  ["in_progress", { status: 409, retryable: true }],
  ["needs_reconciliation", { status: 409, retryable: false }],
  ["discord_rejected", { status: 422, retryable: false }],
  ["rate_limited", { status: 429, retryable: true }],
  ["internal", { status: 500, retryable: true }],
  ["discord_unavailable", { status: 502, retryable: true }],
  ["no_effect", { status: 502, retryable: false }],
  ["busy", { status: 503, retryable: true }],
  ["upstream_timeout", { status: 504, retryable: true }],
]);

export function isJsonObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function projectReceiverJson(
  status: number,
  body: Uint8Array,
  requestId: string,
): { ok: true; request_id: string; result: Record<string, unknown>; version?: number } | {
  ok: false;
  request_id: string;
  error: { code: string; message: string; retryable: boolean };
} | null {
  let parsed: unknown;
  try {
    parsed = JSON.parse(new TextDecoder("utf-8", { fatal: true, ignoreBOM: false }).decode(body));
  } catch {
    return null;
  }
  if (!isJsonObject(parsed)) return null;
  if (typeof parsed["request_id"] !== "string") return null;
  const upstreamId = parsed["request_id"];
  if (!isRequestId(upstreamId) || upstreamId !== requestId) return null;
  if (parsed["ok"] === true) {
    if (status !== 200 || "error" in parsed) return null;
    const result = parsed["result"];
    if (!isJsonObject(result)) return null;
    const projected: { ok: true; request_id: string; result: Record<string, unknown>; version?: number } = {
      ok: true, request_id: requestId, result,
    };
    if ("version" in parsed) {
      const version = parsed["version"];
      if (typeof version !== "number" || !Number.isInteger(version)) return null;
      projected.version = version;
    }
    return projected;
  }
  if (parsed["ok"] !== false) return null;
  const error = parsed["error"];
  if (!isJsonObject(error)) return null;
  const { code, retryable } = error;
  if (typeof code !== "string" || typeof retryable !== "boolean") return null;
  const verdict = RECEIVER_REFUSALS.get(code);
  if (verdict === undefined || verdict.status !== status || verdict.retryable !== retryable) return null;
  return {
    ok: false,
    request_id: requestId,
    error: { code, message: "request refused", retryable },
  };
}

export async function relayReceiverResponse(
  upstream: Response,
  requestId: string = newRequestId(),
  signal?: AbortSignal,
  release: unknown = UNKNOWN_RELEASE,
): Promise<Response> {
  const media = upstream.headers.get("content-type")?.split(";")[0]?.trim().toLowerCase();
  const bodyless = upstream.status === 204 || upstream.status === 205 || upstream.status === 304;
  if (media !== "application/json" || upstream.status < 200 || upstream.status > 599 || bodyless) {
    releaseUpstream(upstream);
    return refuse(503, "unavailable", true, undefined, requestId, release);
  }
  const body = await readReceiverBytes(upstream, MAX_RESPONSE_BYTES, signal);
  const projected = body === null ? null : projectReceiverJson(upstream.status, body, requestId);
  if (projected === null) {
    return refuse(503, "unavailable", true, undefined, requestId, release);
  }
  const headers = relayHeaders(upstream.headers);
  return Response.json(projected, { status: upstream.status, headers });
}

export async function readReceiverBytes(
  upstream: Response,
  limit: number,
  signal?: AbortSignal,
): Promise<Uint8Array | null> {
  const reader = upstream.body?.getReader();
  if (!reader) return null;
  const chunks: Uint8Array[] = [];
  let total = 0;
  try {
    for (;;) {
      signal?.throwIfAborted();
      const step = await boundRead(reader.read(), signal);
      signal?.throwIfAborted();
      if (step.done) break;
      total += step.value.byteLength;
      if (total > limit) {
        releaseReader(reader);
        return null;
      }
      chunks.push(step.value);
    }
  } catch {
    releaseReader(reader);
    return null;
  }
  reader.releaseLock();
  const body = new Uint8Array(total);
  let offset = 0;
  for (const chunk of chunks) {
    body.set(chunk, offset);
    offset += chunk.byteLength;
  }
  return body;
}

function relayHeaders(source: Headers): Headers {
  const headers = new Headers();
  for (const name of RELAYED_RESPONSE_HEADERS) {
    const value = source.get(name);
    if (value !== null) headers.set(name, value);
  }
  const retry = headers.get("retry-after");
  if (retry !== null && !/^\d{1,6}$/.test(retry)) headers.delete("retry-after");
  headers.set("cache-control", "no-store");
  applySecurityHeaders(headers);
  return headers;
}
