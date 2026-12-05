import { boundedBody } from "./control.ts";
import { nntuneApi, type NntuneEnv } from "./nntune.ts";

const TRACK_ID = /^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/;
const MAX_BODY_BYTES = 64 * 1024;
// Leave space for mention neutralization within the deferred transport's 2,000-unit cap.
const MAX_PAGE_UNITS = 1_600;
export const MAX_LYRICS_PAGES = 83; // Escaping can at most double the bounded response.
export const LYRICS_CREDIT = "Lyrics from LRCLIB · lrclib.net";
export const LYRICS_UNAVAILABLE = "Lyrics unavailable right now";
export const NO_LYRICS = "No lyrics for this song";

type Cue = { t_ms: number; text: string };
type Found = { kind: "found"; synced: Cue[]; plain: string };
export type Lyrics = Found | { kind: "none" } | { kind: "unavailable" };
export type LyricsEnv = NntuneEnv & { TWO_MUSIC_LYRICS_ENABLED?: string };
export type PlaybackPosition = { track: string; positionMs: number };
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

function decode(data: unknown, track: string): Lyrics {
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

/** Fetch a fresh result for the display that requested it. */
export async function fetchLyrics(env: LyricsEnv, track: string): Promise<Lyrics> {
  if (!lyricsEnabled(env) || !TRACK_ID.test(track)) return UNAVAILABLE;
  try {
    const { base, headers } = nntuneApi(env);
    const signal = AbortSignal.timeout(4_000);
    const response = await fetch(new URL(`/v1/tracks/${track}/lyrics`, base), {
      headers, redirect: "manual", cache: "no-store", signal,
    });
    if (response.status !== 200) {
      void response.body?.cancel().catch(() => {});
      return response.status === 404 ? NONE : UNAVAILABLE;
    }
    const bytes = await boundedBody(response, MAX_BODY_BYTES, signal);
    if (!bytes) {
      void response.body?.cancel().catch(() => {});
      return UNAVAILABLE;
    }
    return decode(JSON.parse(new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(bytes)), track);
  } catch {
    return UNAVAILABLE;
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

const delay = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

export async function readPosition(response: Response): Promise<PlaybackPosition | null> {
  if (!response.ok) {
    void response.body?.cancel().catch(() => {});
    if (response.status === 410) return null;
    throw Error("playback status unavailable");
  }
  const bytes = await boundedBody(response, 8_192, AbortSignal.timeout(2_000));
  if (!bytes) throw Error("playback status unavailable");
  return playbackPosition(JSON.parse(new TextDecoder().decode(bytes)));
}

/** Follow this song on the actual playback clock for the interaction token's lifetime. */
export async function followLyrics(
  initial: PlaybackPosition | null, load: (track: string) => Promise<Lyrics>, read: () => Promise<PlaybackPosition | null>,
  edit: (text: string, initial: boolean) => Promise<boolean>, until: number, wait = delay,
): Promise<void> {
  if (!initial) return void await edit(NO_LYRICS, true);
  const lyrics = await load(initial.track);
  if (lyrics.kind !== "found" || !lyrics.synced.length) return void await edit(lyricPreview(lyrics, initial.positionMs), true);
  let shown: string | undefined;
  while (Date.now() < until) {
    const current = await read();
    const ended = current?.track !== initial.track;
    const text = ended ? "Playback moved on. Press Lyrics on the card for the current song."
      : lyricPreview(lyrics, current.positionMs);
    if (text !== shown && !await edit(text, shown === undefined)) return;
    if (ended) return;
    shown = text;
    await wait(1_500);
  }
}
