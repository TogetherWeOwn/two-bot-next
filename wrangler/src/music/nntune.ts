import { boundedBody } from "./control.ts";

/**
 * NNTune configuration for the music Worker and its container. NNTune's API
 * sits behind Cloudflare Access until launch, so its service token pair rides
 * with the ntk_ key; the stream Worker is a separate origin (plan N5).
 */
export interface NntuneEnv {
  NNTUNE_API_BASE?: string;
  NNTUNE_API_KEY?: string;
  // Set together or not at all.
  NNTUNE_ACCESS_CLIENT_ID?: string;
  NNTUNE_ACCESS_CLIENT_SECRET?: string;
  NNTUNE_STREAM_ORIGIN?: string;
}

/** An https origin on nntune.com or a subdomain, with no port, path or query. */
function origin(raw: string | undefined): URL {
  const url = new URL(raw ?? "");
  if (url.origin !== raw?.replace(/\/$/, "") || url.protocol !== "https:" || url.port
    || !(url.hostname === "nntune.com" || url.hostname.endsWith(".nntune.com"))) throw Error("invalid NNTune configuration");
  return url;
}

// Credentials are visible ASCII with no spaces: whitespace or an empty value is a broken secret, not a header.
const TOKEN = /^[\x21-\x7e]{1,512}$/;
const utf8 = new TextEncoder();

/** Separate NNTune service-account seats without sharing Discord identifiers. */
export async function nntunePlaybackSession(key: string, app: string, guild: string): Promise<string> {
  const signingKey = await crypto.subtle.importKey("raw", utf8.encode(key), { name: "HMAC", hash: "SHA-256" }, false, ["sign"]);
  const signed = await crypto.subtle.sign("HMAC", signingKey, utf8.encode(`two-music-nntune-session-v1:${app}:${guild}`));
  return [...new Uint8Array(signed, 0, 16)].map((byte) => byte.toString(16).padStart(2, "0")).join("");
}

function access(env: NntuneEnv): Record<string, string> {
  const { NNTUNE_ACCESS_CLIENT_ID: id, NNTUNE_ACCESS_CLIENT_SECRET: secret } = env;
  if (id === undefined && secret === undefined) return {};
  if (!TOKEN.test(id ?? "") || !TOKEN.test(secret ?? "")) throw Error("invalid NNTune configuration");
  return { "cf-access-client-id": id!, "cf-access-client-secret": secret! };
}

/** The API base and request headers; throws when any part is missing or malformed. */
export function nntuneApi(env: NntuneEnv): { base: URL; headers: Record<string, string> } {
  const base = origin(env.NNTUNE_API_BASE);
  const key = env.NNTUNE_API_KEY ?? "";
  if (!key.startsWith("ntk_") || key.length === 4 || !TOKEN.test(key)) throw Error("invalid NNTune configuration");
  return { base, headers: { authorization: `Bearer ${env.NNTUNE_API_KEY}`, ...access(env) } };
}

/**
 * The NNTune variables a playback container receives: all of them once the
 * configuration is complete and valid, otherwise none, so fixture playback
 * never runs with half a credential set.
 */
export function nntuneContainerEnv(env: NntuneEnv): Record<string, string> {
  try {
    nntuneApi(env);
    origin(env.NNTUNE_STREAM_ORIGIN);
  } catch {
    return {};
  }
  const vars: Record<string, string> = {
    NNTUNE_API_BASE: env.NNTUNE_API_BASE!, NNTUNE_API_KEY: env.NNTUNE_API_KEY!, NNTUNE_STREAM_ORIGIN: env.NNTUNE_STREAM_ORIGIN!,
  };
  if (env.NNTUNE_ACCESS_CLIENT_ID !== undefined) {
    vars.NNTUNE_ACCESS_CLIENT_ID = env.NNTUNE_ACCESS_CLIENT_ID;
    vars.NNTUNE_ACCESS_CLIENT_SECRET = env.NNTUNE_ACCESS_CLIENT_SECRET!;
  }
  return vars;
}

export const MBID = /^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/i;
const MAX_BODY_BYTES = 64 * 1024;
const MAX_TEXT_CHARS = 1024;
const utf8Decoder = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });

/** `duration_ms` and `explicit` are left out when NNTune does not send them. */
export type SearchTrack = { mbid: string; title: string; artist: string; release: string; available: boolean; duration_ms?: number; explicit?: true };
/** `transient` is an outage worth falling back from (5xx, 429, unreachable); `refused` is any other answer. */
export type SearchResult = { status: "ok"; tracks: SearchTrack[] } | { status: "transient" } | { status: "refused" };

export type TrackRequestOutcome = "created" | "joined" | "already_requested";
export type RequestResult =
  | { status: "ok"; outcome: TrackRequestOutcome; title: string; artist_name: string }
  | { status: "plan_limit" | "forbidden" | "conflict" | "unavailable" };

export type MemberTrackRequest = {
  id: string; kind: "recording" | "release"; mbid: string; title: string; artist_name: string;
  status: "open" | "fulfilled" | "declined"; created_at: string; resolved_at: string | null; supporters: number;
  progress: "queued" | "fetching" | "ready" | "not_found";
};
export type RequestsResult =
  | { status: "ok"; eligible: boolean; quota: unknown; requests: MemberTrackRequest[] }
  | { status: "unavailable" };

/** One pinned, bearer-authenticated call; undefined when the configuration is broken or the call fails in transit. */
async function call(env: NntuneEnv, path: string, timeoutMs: number, init: { query?: Record<string, string>; body?: object } = {}) {
  try {
    const { base, headers } = nntuneApi(env);
    const url = new URL(path, base);
    for (const [name, value] of Object.entries(init.query ?? {})) url.searchParams.set(name, value);
    const signal = AbortSignal.timeout(timeoutMs);
    const response = await fetch(url, {
      method: init.body ? "POST" : "GET",
      headers: init.body ? { ...headers, "content-type": "application/json" } : headers,
      body: init.body ? JSON.stringify(init.body) : null,
      redirect: "manual", cache: "no-store", signal,
    });
    const bytes = await boundedBody(response, MAX_BODY_BYTES, signal);
    if (!bytes) return;
    let json: unknown;
    try { json = JSON.parse(utf8Decoder.decode(bytes)); } catch { /* an error status may carry no JSON */ }
    return { status: response.status, json: json as Record<string, unknown> | null | undefined };
  } catch { /* unreachable, timed out or misconfigured */ }
}

const text = (value: unknown): value is string => typeof value === "string" && value.length <= MAX_TEXT_CHARS;

function searchTrack(value: unknown): SearchTrack | undefined {
  const { mbid, title, artist: single, artist_credit, release, available, duration_ms, explicit } = (value ?? {}) as Record<string, unknown>;
  // The credit lists every artist; older rows carry only the release artist.
  const artist = text(artist_credit) && artist_credit.trim() ? artist_credit : single;
  if (!text(mbid) || !MBID.test(mbid) || !text(title) || !title.trim() || !text(artist) || typeof available !== "boolean") return;
  return {
    mbid: mbid.toLowerCase(), title, artist, release: text(release) ? release : "", available,
    ...(typeof duration_ms === "number" && Number.isSafeInteger(duration_ms) && duration_ms > 0 && duration_ms <= 0xffff_ffff && { duration_ms }),
    ...(explicit === true && { explicit }),
  };
}

/** GET /v1/search for recordings; the whole MusicBrainz catalogue, each marked playable or requestable. */
export async function searchTracks(env: NntuneEnv, q: string, timeoutMs: number): Promise<SearchResult> {
  const answer = await call(env, "/v1/search", timeoutMs, { query: { q, type: "track", limit: "25" } });
  if (!answer || answer.status === 429 || answer.status >= 500) return { status: "transient" };
  const tracks = answer.json?.tracks;
  if (answer.status !== 200 || !Array.isArray(tracks)) return { status: "refused" };
  return { status: "ok", tracks: tracks.slice(0, 25).flatMap((row) => searchTrack(row) ?? []) };
}

/** POST /v1/track-requests: creates or joins a request, on the bot key's plan allowance. */
export async function requestTrack(env: NntuneEnv, kind: "recording" | "release", mbid: string, timeoutMs = 5_000): Promise<RequestResult> {
  const answer = await call(env, "/v1/track-requests", timeoutMs, { body: { kind, mbid } });
  if (!answer) return { status: "unavailable" };
  if (answer.status === 402) return { status: "plan_limit" };
  if (answer.status === 403) return { status: "forbidden" };
  if (answer.status === 409) return { status: "conflict" };
  const { outcome, title, artist_name } = answer.json ?? {};
  if ((answer.status !== 200 && answer.status !== 201)
    || (outcome !== "created" && outcome !== "joined" && outcome !== "already_requested")
    || !text(title) || !text(artist_name)) return { status: "unavailable" };
  return { status: "ok", outcome, title, artist_name };
}

export type LiveHint = { title: string; artist: string; release?: string; art_url?: string };
/** `duration_ms` is absent when NNTune does not know it yet; the caller asks the metadata route. */
export type LiveTrack = LiveHint & { duration_ms?: number };
/** `live` is a fetch in progress, `available` a track the library already has; a missing endpoint reads as `not_available`. */
export type LiveResult =
  | { status: "live" | "available"; track: LiveTrack }
  | { status: "not_available" | "plan_limit" | "unavailable" };

// NNTune has taken 12.8 s to say a song is not available, and giving up on a `live` answer wastes a charged request.
export const LIVE_REQUEST_TIMEOUT_MS = 15_000;

/** POST /v1/live-requests: starts a live fetch of one recording, charged to the bot key's allowance. */
export async function requestLive(env: NntuneEnv, mbid: string, timeoutMs = LIVE_REQUEST_TIMEOUT_MS): Promise<LiveResult> {
  const answer = await call(env, "/v1/live-requests", timeoutMs, { body: { mbid } });
  if (!answer) return { status: "unavailable" };
  if (answer.status === 402) return { status: "plan_limit" };
  if (answer.status === 404) return { status: "not_available" };
  if (answer.status !== 200) return { status: "unavailable" };
  const { status, track } = answer.json ?? {};
  if (status === "not_available") return { status };
  const row = (track ?? {}) as Record<string, unknown>;
  const { id, title, artist, album, art_url, duration_ms } = row;
  if ((status !== "live" && status !== "available") || typeof id !== "string" || id.toLowerCase() !== mbid.toLowerCase()
    || !text(title) || !title.trim() || !text(artist)
    || (duration_ms != null && (typeof duration_ms !== "number" || !Number.isSafeInteger(duration_ms) || duration_ms <= 0))) return { status: "unavailable" };
  return { status, track: { title, artist, ...(duration_ms != null && { duration_ms }),
    ...(text(album) && album ? { release: album } : {}), ...(text(art_url) && art_url ? { art_url } : {}) } };
}

/** GET /v1/me/track-requests: the key owner's requests and where each stands. */
export async function listRequests(env: NntuneEnv, timeoutMs = 5_000): Promise<RequestsResult> {
  const answer = await call(env, "/v1/me/track-requests", timeoutMs);
  const { eligible, quota, requests } = answer?.json ?? {};
  if (answer?.status !== 200 || typeof eligible !== "boolean" || !Array.isArray(requests)) return { status: "unavailable" };
  return { status: "ok", eligible, quota, requests: requests.flatMap((row) => memberRequest(row) ?? []) };
}

function memberRequest(value: unknown): MemberTrackRequest | undefined {
  const row = (value ?? {}) as Record<string, unknown>;
  const { id, kind, mbid, title, artist_name, status, created_at, resolved_at, supporters, progress } = row;
  if (!text(id) || (kind !== "recording" && kind !== "release") || !text(mbid) || !text(title) || !text(artist_name)
    || (status !== "open" && status !== "fulfilled" && status !== "declined") || !text(created_at)
    || !(resolved_at === null || text(resolved_at)) || typeof supporters !== "number"
    || !["queued", "fetching", "ready", "not_found"].includes(progress as string)) return;
  return { id, kind, mbid, title, artist_name, status, created_at, resolved_at, supporters, progress: progress as MemberTrackRequest["progress"] };
}
