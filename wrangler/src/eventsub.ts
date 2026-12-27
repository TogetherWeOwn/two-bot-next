import { TokenBuckets } from "./redirect.ts";
import { LOG_QUERY_URL } from "./alert-rules.ts";
import { UNKNOWN_RELEASE, normalizeRelease } from "./error-events.ts";
import { FORWARDING_DEADLINE_HEADER, FORWARDING_TIMEOUT_HEADER } from "./internal-actions.ts";
import { REQUEST_ID_HEADER, ensureRequestId, isRequestId, newRequestId } from "./request-id.ts";
import { applySecurityHeaders, withSecurityHeaders } from "./security-headers.ts";

export const EVENTSUB_PATH = "/hooks/twitch";
export const EVENTSUB_RECEIVER_PORT = 8092;
export const EVENTSUB_RECEIVER_BIND = `0.0.0.0:${EVENTSUB_RECEIVER_PORT}`;
export const MAX_BODY_BYTES = 64 * 1024;
export const MAX_CHALLENGE_BYTES = 256;
export const BODY_TIMEOUT_MS = 5_000;
export const REQUEST_TIMEOUT_MS = 20_000;
export const MAX_IN_FLIGHT = 8;
export const MAX_RESPONSE_BYTES = 64 * 1024;

export interface EventsubIngressEnv {
  EVENTSUB_INGRESS?: string;
  TWO_EVENTSUB?: string;
}

export function eventsubReceiverEnabled(env: EventsubIngressEnv): boolean {
  return env.TWO_EVENTSUB === "1";
}

export function eventsubIngressEnabled(env: EventsubIngressEnv): boolean {
  return env.EVENTSUB_INGRESS === "1" && eventsubReceiverEnabled(env);
}

// Every value must be one printable-ASCII token without commas, so a duplicated header
// (which Headers joins with ", ") or an injected list never reaches the receiver's singleton check.
const DELIVERY_HEADERS = [
  ["twitch-eventsub-message-id", 128, /^[A-Za-z0-9_-]+$/],
  ["twitch-eventsub-message-timestamp", 64, /^[\x21-\x7e]+$/],
  ["twitch-eventsub-message-type", 64, /^[\x21-\x7e]+$/],
] as const;
const SIGNATURE_HEADER = "twitch-eventsub-message-signature";
const SIGNATURE_PREFIX = "sha256=";
const SIGNATURE_MAX = 128;
const HEADER_VALUE = /^[\x21-\x7e]+$/;
const CONTENT_TYPES = ["application/json", "application/json; charset=utf-8"];

export const REFRESH_SECRET_HEADER = "x-two-eventsub-secret";
export const REFRESH_TIMESTAMP_HEADER = "x-two-eventsub-timestamp";
export const REFRESH_NONCE_HEADER = "x-two-eventsub-nonce";
export const REFRESH_SIGNATURE_HEADER = "x-two-eventsub-signature";
const REFRESH_HEADERS = [
  REFRESH_SECRET_HEADER,
  REFRESH_TIMESTAMP_HEADER,
  REFRESH_NONCE_HEADER,
  REFRESH_SIGNATURE_HEADER,
] as const;

const eventsubBuckets = new TokenBuckets({ capacity: 20, refillPerSecond: 1 });
let inFlight = 0;

export function resetEventsubIngressLimits(): void {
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
    event: "eventsub_ingress",
    status,
    error_class: code,
    request_id: requestId,
    release: normalizeRelease(release),
    log_url: LOG_QUERY_URL,
  }));
  return envelope(status, code, retryable, headers, requestId);
}

export function isEventsubRequest(request: Request): boolean {
  if (request.method !== "POST") return false;
  const url = new URL(request.url);
  return url.pathname === EVENTSUB_PATH && url.search === "" && !request.url.includes("?");
}

export function allowlistedHeaders(
  source: Headers,
  requestId: string = ensureRequestId(source.get(REQUEST_ID_HEADER)),
  release: unknown = UNKNOWN_RELEASE,
): { headers: Headers } | { refusal: Response } {
  const media = source.get("content-type");
  if (
    media === null || media.length > 128 || !CONTENT_TYPES.includes(media.toLowerCase()) ||
    source.has("content-encoding")
  ) {
    return { refusal: refuse(415, "unsupported_media_type", false, undefined, requestId, release) };
  }
  for (const name of REFRESH_HEADERS) {
    if (source.has(name)) {
      return { refusal: refuse(400, "malformed", false, undefined, requestId, release) };
    }
  }
  const headers = new Headers({ "content-type": media });
  for (const [name, max, alphabet] of DELIVERY_HEADERS) {
    const value = source.get(name);
    if (value === null || value === "") return { refusal: refuse(401, "unauthorized", false, undefined, requestId, release) };
    if (value.length > max || !alphabet.test(value)) {
      return { refusal: refuse(400, "malformed", false, undefined, requestId, release) };
    }
    headers.set(name, value);
  }
  const signature = source.get(SIGNATURE_HEADER);
  if (signature === null || signature === "") return { refusal: refuse(401, "unauthorized", false, undefined, requestId, release) };
  if (
    signature.length > SIGNATURE_MAX || !HEADER_VALUE.test(signature) ||
    !signature.startsWith(SIGNATURE_PREFIX)
  ) {
    return { refusal: refuse(400, "malformed", false, undefined, requestId, release) };
  }
  headers.set(SIGNATURE_HEADER, signature);
  headers.set(REQUEST_ID_HEADER, requestId);
  return { headers };
}

export type BodyRead = { bytes: Uint8Array } | { refusal: Response };

export async function readBody(
  request: Request,
  requestId: string = ensureRequestId(request.headers.get(REQUEST_ID_HEADER)),
  release: unknown = UNKNOWN_RELEASE,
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
      const step = await Promise.race([reader.read(), timeout]);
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

export interface RefreshSigningInput {
  reloadKey: string;
  secret: string;
  requestId: string;
  timestamp?: string;
  nonce?: string;
}

function hexOf(bytes: Uint8Array): string {
  return [...bytes].map((b) => b.toString(16).padStart(2, "0")).join("");
}

export async function signEventsubRefresh(input: RefreshSigningInput): Promise<Headers | null> {
  if (input.reloadKey === "" || input.secret === "") return null;
  const enc = new TextEncoder();
  const timestamp = input.timestamp ?? String(Math.floor(Date.now() / 1000));
  const nonce = input.nonce ?? hexOf(crypto.getRandomValues(new Uint8Array(16)));
  const secretHash = hexOf(new Uint8Array(await crypto.subtle.digest("SHA-256", enc.encode(input.secret))));
  const canonical = `POST\n${EVENTSUB_PATH}\n${timestamp}\n${nonce}\n${input.requestId}\n${secretHash}`;
  const key = await crypto.subtle.importKey(
    "raw",
    enc.encode(input.reloadKey),
    { name: "HMAC", hash: "SHA-256" },
    false,
    ["sign"],
  );
  const signature = hexOf(new Uint8Array(await crypto.subtle.sign("HMAC", key, enc.encode(canonical))));
  const headers = new Headers();
  headers.set(REFRESH_SECRET_HEADER, input.secret);
  headers.set(REFRESH_TIMESTAMP_HEADER, timestamp);
  headers.set(REFRESH_NONCE_HEADER, nonce);
  headers.set(REFRESH_SIGNATURE_HEADER, `${SIGNATURE_PREFIX}${signature}`);
  return headers;
}

export async function handleEventsubIngress(
  request: Request,
  clientKey: string,
  forward: (sanitized: Request) => Promise<Response>,
  release: unknown = UNKNOWN_RELEASE,
  requestId: string = ensureRequestId(request.headers.get(REQUEST_ID_HEADER)),
): Promise<Response> {
  if (!isEventsubRequest(request)) return notFound();
  const verdict = eventsubBuckets.take(clientKey);
  if (!verdict.allowed) {
    return refuse(429, "rate_limited", true, { "retry-after": String(verdict.retryAfter) }, requestId, release);
  }
  const checked = allowlistedHeaders(request.headers, requestId, release);
  if ("refusal" in checked) return checked.refusal;
  if (inFlight >= MAX_IN_FLIGHT) return refuse(429, "rate_limited", true, { "retry-after": "1" }, requestId, release);
  inFlight++;
  let forwardPromise: Promise<Response> | undefined;
  try {
    const body = await readBody(request, requestId, release);
    if ("refusal" in body) return body.refusal;
    const timeoutSignal = AbortSignal.timeout(REQUEST_TIMEOUT_MS);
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
      `https://worker.invalid${EVENTSUB_PATH}`,
      checked.headers,
      body.bytes,
      signal,
    );
    sanitized.headers.set(FORWARDING_DEADLINE_HEADER, String(Date.now() + REQUEST_TIMEOUT_MS));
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
      timer = setTimeout(() => resolve("timeout"), REQUEST_TIMEOUT_MS);
    });
    try {
      const upstream = await Promise.race([forwardPromise, deadline]);
      if (upstream === "timeout" || upstream.headers.has(FORWARDING_TIMEOUT_HEADER)) {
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

const RELAYED_RESPONSE_HEADERS = ["content-type", "retry-after"];

function boundRead<T>(work: Promise<T>, signal?: AbortSignal): Promise<T> {
  if (!signal) return work;
  if (signal.aborted) return Promise.reject(new Error("receiver deadline exceeded"));
  let onAbort = () => {};
  const aborted = new Promise<never>((_, reject) => {
    onAbort = () => reject(new Error("receiver deadline exceeded"));
    signal.addEventListener("abort", onAbort, { once: true });
  });
  return Promise.race([work, aborted]).finally(() => {
    signal.removeEventListener("abort", onAbort);
  });
}

function releaseUpstream(upstream: Response): void {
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
  ["not_found", { status: 404, retryable: false }],
  ["method_not_allowed", { status: 405, retryable: false }],
  ["request_timeout", { status: 408, retryable: true }],
  ["payload_too_large", { status: 413, retryable: false }],
  ["unsupported_media_type", { status: 415, retryable: false }],
  ["busy", { status: 503, retryable: true }],
  ["upstream_timeout", { status: 503, retryable: true }],
  ["unavailable", { status: 503, retryable: true }],
]);

function isChallengeBytes(body: Uint8Array): boolean {
  if (body.byteLength === 0 || body.byteLength > MAX_CHALLENGE_BYTES) return false;
  return body.every((byte) => byte >= 0x21 && byte <= 0x7e);
}

function projectReceiverJson(
  status: number,
  body: Uint8Array,
  requestId: string,
): { ok: true; request_id: string } | {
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
  if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) return null;
  const candidate = parsed as Record<string, unknown>;
  if (typeof candidate["request_id"] !== "string") return null;
  const upstreamId = candidate["request_id"] as string;
  if (!isRequestId(upstreamId) || upstreamId !== requestId) return null;
  if (candidate["ok"] === true) {
    if (status !== 200 || "error" in candidate) return null;
    return { ok: true, request_id: requestId };
  }
  if (candidate["ok"] !== false) return null;
  const error = candidate["error"];
  if (typeof error !== "object" || error === null || Array.isArray(error)) return null;
  const { code, retryable } = error as Record<string, unknown>;
  if (typeof code !== "string" || typeof retryable !== "boolean") return null;
  const verdict = RECEIVER_REFUSALS.get(code);
  if (verdict === undefined || verdict.status !== status || verdict.retryable !== retryable) return null;
  return {
    ok: false,
    request_id: requestId,
    error: { code, message: "request refused", retryable },
  };
}

export async function relayEventsubResponse(
  upstream: Response,
  requestId: string = newRequestId(),
  signal?: AbortSignal,
  release: unknown = UNKNOWN_RELEASE,
): Promise<Response> {
  const media = upstream.headers.get("content-type")?.split(";")[0]?.trim().toLowerCase();
  const bodyless = upstream.status === 204 || upstream.status === 205 || upstream.status === 304;
  const isChallenge = media === "text/plain" && upstream.status === 200;
  const isEnvelope = media === "application/json";
  if (bodyless || upstream.status < 200 || upstream.status > 599 || (!isChallenge && !isEnvelope)) {
    releaseUpstream(upstream);
    return refuse(503, "unavailable", true, undefined, requestId, release);
  }
  const limit = isChallenge ? MAX_CHALLENGE_BYTES : MAX_RESPONSE_BYTES;
  const reader = upstream.body?.getReader();
  if (!reader) {
    releaseUpstream(upstream);
    return refuse(503, "unavailable", true, undefined, requestId, release);
  }
  const chunks: Uint8Array[] = [];
  let total = 0;
  try {
    for (;;) {
      if (signal?.aborted) {
        releaseReader(reader);
        return refuse(503, "unavailable", true, undefined, requestId, release);
      }
      let step: ReadableStreamReadResult<Uint8Array>;
      try {
        step = await boundRead(reader.read(), signal);
      } catch {
        releaseReader(reader);
        return refuse(503, "unavailable", true, undefined, requestId, release);
      }
      if (step.done) break;
      total += step.value.byteLength;
      if (total > limit) {
        releaseReader(reader);
        return refuse(503, "unavailable", true, undefined, requestId, release);
      }
      chunks.push(step.value);
    }
  } catch {
    return refuse(503, "unavailable", true, undefined, requestId, release);
  }
  const body = new Uint8Array(total);
  let offset = 0;
  for (const chunk of chunks) {
    body.set(chunk, offset);
    offset += chunk.byteLength;
  }
  if (isChallenge) {
    if (!isChallengeBytes(body)) {
      return refuse(503, "unavailable", true, undefined, requestId, release);
    }
    return new Response(body, { status: 200, headers: relayHeaders(upstream.headers, media!) });
  }
  const projected = projectReceiverJson(upstream.status, body, requestId);
  if (projected === null) {
    return refuse(503, "unavailable", true, undefined, requestId, release);
  }
  return Response.json(projected, { status: upstream.status, headers: relayHeaders(upstream.headers, media!) });
}

function relayHeaders(source: Headers, media: string): Headers {
  const headers = new Headers({ "content-type": media });
  const retry = source.get("retry-after");
  if (retry !== null && /^\d{1,6}$/.test(retry)) headers.set("retry-after", retry);
  headers.set("cache-control", "no-store");
  applySecurityHeaders(headers);
  return headers;
}
