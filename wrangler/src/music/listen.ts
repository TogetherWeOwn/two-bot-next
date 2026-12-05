import { boundedBody } from "./control.ts";
import { nntuneApi, type NntuneEnv } from "./nntune.ts";
import type { Track } from "./scrobbler.ts";

const utf8 = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });
const MBID = /^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/i;
type HistoryStart = { played_at_us: number; source: "queue" | "similar" | "radio";
  requester_user_id: string | null; requested_at_ms: number | null };
export type PlaybackReport = { recording_mbid: string; play: number; started_at: number; played_ms?: number; history?: HistoryStart };
export async function playbackReport(request: Request): Promise<PlaybackReport | undefined> {
  const body = await boundedBody(request, 512, AbortSignal.timeout(2_000));
  if (!body) return;
  try {
    const data = JSON.parse(utf8.decode(body));
    const { recording_mbid, play, started_at, played_ms, history } = data;
    const keys = played_ms === undefined ? "play,recording_mbid,started_at" : "play,played_ms,recording_mbid,started_at";
    const now = Math.floor(Date.now() / 1_000);
    if (Object.keys(data).sort().join() !== (history === undefined ? keys : `history,${keys}`) || typeof recording_mbid !== "string" || !MBID.test(recording_mbid)
      || !Number.isSafeInteger(play) || play < 1 || !Number.isSafeInteger(started_at) || started_at > now
      || started_at < now - 86_400 || (played_ms !== undefined
        && (!Number.isSafeInteger(played_ms) || played_ms < 20 || played_ms % 20 !== 0 || played_ms > (now - started_at + 2) * 1_000))) return;
    if (history !== undefined) {
      const { played_at_us, source, requester_user_id, requested_at_ms } = history;
      if (played_ms !== undefined || !Number.isSafeInteger(played_at_us) || Math.floor(played_at_us / 1e6) !== started_at
        || !["queue", "similar", "radio"].includes(source)
        || (requester_user_id === null ? requested_at_ms !== null : source !== "queue" ||
          typeof requester_user_id !== "string" || !/^[1-9]\d{16,19}$/.test(requester_user_id) ||
          !Number.isSafeInteger(requested_at_ms) || requested_at_ms > played_at_us / 1000)) return;
      return { recording_mbid, play, started_at, history: { played_at_us, source, requester_user_id, requested_at_ms } };
    }
    return { recording_mbid, play, started_at, ...(played_ms === undefined ? {} : { played_ms }) };
  } catch { /* malformed report */ }
}

/** Build only ListenBrainz's track fields from NNTune's recording response. */
export async function listenMetadata(env: NntuneEnv, recording: string, deadline?: AbortSignal): Promise<{ track: Track; durationMs: number } | undefined> {
  if (!MBID.test(recording)) return;
  const { base, headers } = nntuneApi(env);
  const timeout = AbortSignal.timeout(3_000);
  const signal = deadline ? AbortSignal.any([timeout, deadline]) : timeout;
  const response = await fetch(new URL(`/v1/tracks/${recording}`, base), { headers, redirect: "manual", signal });
  if (!response.ok) {
    void response.body?.cancel().catch(() => {});
    return;
  }
  const body = await boundedBody(response, 64 * 1024, signal);
  if (!body) return;
  const { mbid, title, artist, release, release_mbid, artist_mbid, duration_ms } = JSON.parse(utf8.decode(body));
  if (mbid !== recording || typeof title !== "string" || typeof artist !== "string") return;
  return { track: {
    track_name: title,
    artist_name: artist,
    release_name: typeof release === "string" ? release : undefined,
    additional_info: {
      recording_mbid: mbid,
      release_mbid: typeof release_mbid === "string" ? release_mbid : undefined,
      artist_mbids: typeof artist_mbid === "string" ? [artist_mbid] : [],
    },
  }, durationMs: typeof duration_ms === "number" ? duration_ms : 0 };
}
/** A stable outbox key scoped to one play in a lease; never part of the public payload. */
export async function playbackUuid(identity: number, epoch: number, play: number): Promise<string> {
  const bytes = new Uint8Array(await crypto.subtle.digest("SHA-256", new TextEncoder().encode(`${identity}:${epoch}:${play}`)));
  bytes[6] = 0x40 | (bytes[6]! & 0x0f);
  bytes[8] = 0x80 | (bytes[8]! & 0x3f);
  const hex = Array.from(bytes.subarray(0, 16), (byte) => byte.toString(16).padStart(2, "0")).join("");
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}
