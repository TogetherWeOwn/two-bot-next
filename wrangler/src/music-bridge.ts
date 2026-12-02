// Private two-bot <-> TWO Music control hops (docs/music-voice-node-spike.md).
// Workers only route; the receiver verifies the envelope and claims the nonce.
import { boundedBody } from "./music/control.ts";

export const MUSIC_HOST = "music.internal";
export const MUSIC_CALLBACK_PREFIX = "/internal/music/";
const FORWARD_TIMEOUT_MS = 10_000;
const SIGNED_HEADERS = ["content-type", "x-music-timestamp", "x-music-nonce", "x-music-signature"];

function unavailable(): Response {
  return new Response(null, { status: 503, headers: { "cache-control": "no-store" } });
}

/** Exact "1" only; anything else, including absence, keeps music dark. */
export function musicEnabled(env: { TWO_MUSIC_ENABLED?: string }): boolean {
  return env.TWO_MUSIC_ENABLED === "1";
}

/** A fresh request for `origin`, or undefined for anything but a plain control call. */
export async function controlRequest(request: Request, origin: string): Promise<Request | undefined> {
  const url = new URL(request.url);
  if ((request.method !== "GET" && request.method !== "POST") || url.username || url.password
    || !url.pathname.startsWith("/internal/") || url.pathname.length + url.search.length > 2048) return;
  const body = await boundedBody(request);
  if (!body) return;
  const headers = new Headers();
  for (const name of SIGNED_HEADERS) {
    const value = request.headers.get(name);
    if (value !== null) headers.set(name, value);
  }
  return new Request(new URL(url.pathname + url.search, origin), {
    method: request.method, headers, body: request.method === "POST" ? body : null, redirect: "manual",
  });
}

/** Relays only status, content type and a bounded body; every failure is a bare 503. */
export async function forwardControl(request: Request, target: Fetcher | undefined, origin: string): Promise<Response> {
  if (!target) return unavailable();
  const forward = await controlRequest(request, origin);
  if (!forward) return new Response(null, { status: 400 });
  const signal = AbortSignal.timeout(FORWARD_TIMEOUT_MS);
  try {
    const upstream = await target.fetch(new Request(forward, { signal }));
    const body = await boundedBody(upstream);
    if (!body) return unavailable();
    const headers = new Headers({ "cache-control": "no-store" });
    const type = upstream.headers.get("content-type");
    if (type) headers.set("content-type", type);
    return new Response([204, 205, 304].includes(upstream.status) ? null : body, {
      status: upstream.status, headers,
    });
  } catch {
    return unavailable();
  }
}
