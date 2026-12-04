import { boundedBody } from "./control.ts";
import { nntuneApi, type NntuneEnv } from "./nntune.ts";

const TRACK_ID = /^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/;
const MAX_TRACKS = 200;
const MAX_PENDING = 8;
const MAX_BODY_BYTES = 64 * 1024;
const MAX_PAGE_UNITS = 4_000; // Discord embed descriptions allow 4,096.
export const MAX_LYRICS_PAGES = 34; // Escaping can at most double the bounded response.
export const LYRICS_CREDIT = "Lyrics: LRCLIB";
export const LYRICS_UNAVAILABLE = "Lyrics unavailable right now";
export const NO_LYRICS = "No lyrics for this song";

type Cue = { t_ms: number; text: string };
type Found = { kind: "found"; synced: Cue[]; plain: string };
export type Lyrics = Found | { kind: "none" } | { kind: "unavailable" };
export type LyricsEnv = NntuneEnv & { TWO_MUSIC_LYRICS_ENABLED?: string };
export type PlaybackPosition = { track: string; positionMs: number };
type Entry = {
  lyrics: Exclude<Lyrics, { kind: "unavailable" }>;
  etag: string | null;
  policy: string;
  freshUntil: number;
};

const NONE = { kind: "none" } as const;
const UNAVAILABLE = { kind: "unavailable" } as const;

export function lyricsEnabled(env: Pick<LyricsEnv, "TWO_MUSIC_LYRICS_ENABLED">): boolean {
  return env.TWO_MUSIC_LYRICS_ENABLED === "1";
}

/** Reuses /control status, which reads the same queue position as the card clock. */
export function playbackPosition(status: unknown): PlaybackPosition | null {
  const { current, position_ms: positionMs } = (status ?? {}) as Record<string, unknown>;
  if (current === null && positionMs === null) return null;
  if (typeof current !== "string" || !TRACK_ID.test(current) || typeof positionMs !== "number"
    || !Number.isSafeInteger(positionMs) || positionMs < 0) throw Error("invalid playback position");
  return { track: current, positionMs };
}

function decode(data: unknown, track: string): Entry["lyrics"] {
  const { track_id, synced, plain, instrumental, source, fetched_at } = (data ?? {}) as Record<string, unknown>;
  // The proposed fixture names the source. NNTune's API may omit attribution.
  if (track_id !== track || (source !== undefined && source !== "LRCLIB") || typeof instrumental !== "boolean"
    || typeof fetched_at !== "string" || !Number.isFinite(Date.parse(fetched_at))
    || !(plain === null || typeof plain === "string")
    || !(synced === null || Array.isArray(synced))) throw Error("invalid lyrics response");
  if (instrumental) return NONE;
  const cues: Cue[] = [];
  for (const cue of synced ?? []) {
    if (!cue || !Number.isSafeInteger(cue.t_ms) || cue.t_ms < 0 || typeof cue.text !== "string") {
      throw Error("invalid lyrics cue");
    }
    if (cue.text.trim()) cues.push({ t_ms: cue.t_ms, text: cue.text });
  }
  cues.sort((a, b) => a.t_ms - b.t_ms);
  const text = plain?.trim() ?? "";
  return text || cues.length ? { kind: "found", synced: cues, plain: text } : NONE;
}

function cacheEntry(response: Response, lyrics: Entry["lyrics"], previous?: Entry): Entry | undefined {
  const policy = response.headers.get("cache-control") ?? previous?.policy ?? "";
  const directives = new Map(policy.toLowerCase().split(",").map((part) => {
    const [name, value] = part.trim().split("=", 2);
    return [name?.trim(), value?.trim()] as const;
  }));
  if (directives.has("no-store") || response.headers.get("vary")?.split(",").some((v) => v.trim() === "*")) return;
  const maxAge = /^(?:"(\d+)"|(\d+))$/.exec(directives.get("max-age") ?? "");
  const seconds = Number(maxAge?.[1] ?? maxAge?.[2] ?? "0");
  const now = Date.now();
  const age = Math.max(0, Number(response.headers.get("age")) || 0,
    (now - Date.parse(response.headers.get("date") ?? "")) / 1_000 || 0);
  const freshUntil = now + (directives.has("no-cache") ? 0 : Math.max(0, Math.min(seconds, 86_400) - age) * 1_000);
  const rawTag = response.headers.get("etag") ?? previous?.etag ?? "";
  const etag = /^(?:W\/)?"[\x21\x23-\x7e]{0,256}"$/.test(rawTag) ? rawTag : null;
  if (etag || freshUntil > now) return { lyrics, policy, etag, freshUntil };
}

/** Private memory cache for one deployment's NNTune credential. */
export class LyricsCache {
  readonly #env: LyricsEnv;
  readonly #entries = new Map<string, Entry>();
  readonly #pending = new Map<string, Promise<Lyrics>>();

  constructor(env: LyricsEnv) {
    this.#env = env;
  }

  async get(track: string): Promise<Lyrics> {
    if (!lyricsEnabled(this.#env) || !TRACK_ID.test(track)) return UNAVAILABLE;
    const previous = this.#entries.get(track);
    if (previous) {
      // Map iteration starts with the least recently used entry.
      this.#entries.delete(track);
      this.#entries.set(track, previous);
      if (previous.freshUntil > Date.now()) return previous.lyrics;
    }
    const pending = this.#pending.get(track);
    if (pending) return pending;
    if (this.#pending.size >= MAX_PENDING) return UNAVAILABLE;
    const request = this.#fetch(track, previous).finally(() => this.#pending.delete(track));
    this.#pending.set(track, request);
    return request;
  }

  async #fetch(track: string, previous?: Entry): Promise<Lyrics> {
    try {
      const { base, headers } = nntuneApi(this.#env);
      if (previous?.etag) headers["if-none-match"] = previous.etag;
      const signal = AbortSignal.timeout(4_000);
      const response = await fetch(new URL(`/v1/tracks/${track}/lyrics`, base), {
        headers, redirect: "manual", signal,
      });
      let lyrics: Entry["lyrics"];
      if (response.status === 200) {
        const bytes = await boundedBody(response, MAX_BODY_BYTES, signal);
        if (!bytes) {
          void response.body?.cancel().catch(() => {});
          return UNAVAILABLE;
        }
        lyrics = decode(JSON.parse(new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(bytes)), track);
      } else {
        void response.body?.cancel().catch(() => {});
        if (response.status === 404) lyrics = NONE;
        else if (response.status === 304 && previous?.etag) lyrics = previous.lyrics;
        else return UNAVAILABLE;
      }
      const updated = cacheEntry(response, lyrics, response.status === 304 ? previous : undefined);
      this.#entries.delete(track);
      if (updated) this.#entries.set(track, updated);
      if (this.#entries.size > MAX_TRACKS) this.#entries.delete(this.#entries.keys().next().value!);
      return lyrics;
    } catch {
      return UNAVAILABLE;
    }
  }
}

// Keep lyric text literal in Discord and count escaped UTF-16 units.
const escape = (char: string) => /[\\`*_~|\[\]<>#]/.test(char) ? `\\${char}` : char;

function clip(text: string, limit: number): string {
  let result = "";
  for (const char of text) {
    const literal = escape(char);
    if (result.length + literal.length > limit) return result + "…";
    result += literal;
  }
  return result;
}

export function lyricPreview(lyrics: Lyrics, positionMs: number): string {
  if (lyrics.kind !== "found") return lyrics.kind === "none" ? NO_LYRICS : LYRICS_UNAVAILABLE;
  if (!lyrics.synced.length) {
    return clip(lyrics.plain.split(/\r?\n/).filter((line) => line.trim()).slice(0, 3).join("\n"), 1_800);
  }
  const next = lyrics.synced.findIndex((cue) => cue.t_ms > positionMs);
  const current = lyrics.synced[(next === -1 ? lyrics.synced.length : next) - 1];
  return [current && `**Now** ${clip(current.text, 880)}`,
    next >= 0 && `**Next** ${clip(lyrics.synced[next]!.text, 880)}`].filter(Boolean).join("\n");
}

export function lyricPages(lyrics: Lyrics): string[] {
  if (lyrics.kind !== "found") return [lyrics.kind === "none" ? NO_LYRICS : LYRICS_UNAVAILABLE];
  const text = lyrics.plain || lyrics.synced.map((cue) => cue.text).join("\n");
  const pages: string[] = [];
  let page = "";
  for (const char of text) {
    const literal = escape(char);
    if (page.length + literal.length > MAX_PAGE_UNITS) {
      pages.push(page);
      page = "";
    }
    page += literal;
  }
  if (page) pages.push(page);
  return pages;
}

export function lyricPage(lyrics: Lyrics, requested: number) {
  const pages = lyricPages(lyrics);
  const page = Math.min(Math.max(1, Math.trunc(requested) || 1), pages.length);
  return { kind: "lyrics", description: pages[page - 1]!, page, pages: pages.length };
}
