import { boundedBody, MAX_CONTROL_BODY, PLAY_ROUTE, PLAY_WINDOW_MS } from "./music/control.ts";

export const MUSIC_HOST = "music.internal";
export const MUSIC_CALLBACK_PREFIX = "/internal/music/";
export const FORWARD_TIMEOUT_MS = 10_000;
const SIGNED_HEADERS = ["content-type", "x-music-timestamp", "x-music-nonce", "x-music-signature"];

function unavailable(): Response {
  return new Response(null, { status: 503, headers: { "cache-control": "no-store" } });
}

/** Only a failed Discord check carries this reason. Other upstream errors stay generic. */
export function startRefusal(status: 403 | 503): Response {
  const headers = new Headers({ "cache-control": "no-store" });
  if (status === 503) headers.set("x-music-permission", "unverified");
  return new Response(null, { status, headers });
}

export function permissionUnverified(response: Response): boolean {
  return response.status === 503 && response.headers.get("x-music-permission") === "unverified";
}

export function musicEnabled(env: { TWO_MUSIC_ENABLED?: string }): boolean {
  return env.TWO_MUSIC_ENABLED === "1";
}

export async function controlRequest(request: Request, origin: string, signal: AbortSignal): Promise<Request | undefined> {
  const url = new URL(request.url);
  if ((request.method !== "GET" && request.method !== "POST") || url.username || url.password
    || !url.pathname.startsWith("/internal/") || url.pathname.length > 2048
    || url.href.includes("?")) return;
  const body = await boundedBody(request, MAX_CONTROL_BODY, signal);
  if (!body) return;
  const headers = new Headers();
  for (const name of SIGNED_HEADERS) {
    const value = request.headers.get(name);
    if (value !== null) headers.set(name, value);
  }
  return new Request(new URL(url.pathname, origin), {
    method: request.method, headers, body: request.method === "POST" ? body : null, redirect: "manual", signal,
  });
}

export async function relayControl(send: (forward: Request) => Promise<Response>, forward: Request, signal: AbortSignal) {
  try {
    if (signal.aborted) return unavailable();
    const upstream = await Promise.race([send(forward), new Promise<never>((_, reject) => {
      signal.addEventListener("abort", () => reject(signal.reason), { once: true });
      if (signal.aborted) reject(signal.reason);
    })]);
    if (upstream.status < 200 || upstream.status >= 300) {
      upstream.body?.cancel().catch(() => {});
      if (permissionUnverified(upstream)) return startRefusal(503);
      return upstream.status >= 400 && upstream.status < 500
        ? new Response(null, { status: upstream.status, headers: { "cache-control": "no-store" } }) : unavailable();
    }
    const body = await boundedBody(upstream, MAX_CONTROL_BODY, signal);
    if (!body) return unavailable();
    const headers = new Headers({ "cache-control": "no-store" });
    const type = upstream.headers.get("content-type");
    if (type) headers.set("content-type", type);
    return new Response([204, 205, 304].includes(upstream.status) ? null : body, { status: upstream.status, headers });
  } catch {
    return unavailable();
  }
}

export async function forwardControl(request: Request, target: Fetcher | undefined, origin: string): Promise<Response> {
  if (!target) return unavailable();
  const timeout = new URL(request.url).pathname === PLAY_ROUTE ? PLAY_WINDOW_MS + 5_000 : FORWARD_TIMEOUT_MS;
  const signal = AbortSignal.timeout(timeout);
  const forward = await controlRequest(request, origin, signal);
  if (!forward) return new Response(null, { status: 400 });
  return relayControl((request) => target.fetch(request), forward, signal);
}
