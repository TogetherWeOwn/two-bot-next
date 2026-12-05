import { boundedBody } from "./control.ts";
import { nntuneApi, type NntuneEnv } from "./nntune.ts";

const TRACK_ID = /^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/;
const RFC3339 = /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})$/i;
const MAX_BODY_BYTES = 64 * 1024;
// Leave space for mention neutralization within the deferred transport's 2,000-unit cap.
const MAX_PAGE_UNITS = 1_600;
export const MAX_LYRICS_PAGES = 83; // Escaping can at most double the bounded response.
export const LYRICS_UNAVAILABLE = "Lyrics unavailable right now";
export const NO_LYRICS = "No lyrics for this song";

type Cue = { t_ms: number; text: string };
type Found = { kind: "found"; synced: Cue[]; plain: string };
export type Lyrics = Found | { kind: "none" } | { kind: "unavailable" };
type DisplayLyrics = { lyrics: Lyrics; refresh?: { after: number; read: () => Promise<DisplayLyrics> } };
type CachedLyrics = { lyrics: Lyrics; policy: string; tag: string };
export type LyricsEnv = NntuneEnv & { TWO_MUSIC_LYRICS_ENABLED?: string };
export type PlaybackPosition = { track: string; positionMs: number };
const NONE = { kind: "none" } as const;
const UNAVAILABLE = { kind: "unavailable" } as const;
// Share only the cooldown time across displays using this NNTune binding.
const retryUntil = new WeakMap<LyricsEnv, number>();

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
  if (track_id !== track || source !== "LRCLIB" || typeof instrumental !== "boolean"
    || typeof fetched_at !== "string" || !RFC3339.test(fetched_at) || !Number.isFinite(Date.parse(fetched_at))
    || !(plain === null || typeof plain === "string")
    || !(synced === null || Array.isArray(synced))) throw Error("invalid lyrics response");
  const cues: Cue[] = [];
  for (const cue of synced ?? []) {
    if (!cue || !Number.isSafeInteger(cue.t_ms) || cue.t_ms < 0 || typeof cue.text !== "string") {
      throw Error("invalid lyrics cue");
    }
    if (cue.text.trim()) cues.push({ t_ms: cue.t_ms, text: cue.text });
  }
  cues.sort((a, b) => a.t_ms - b.t_ms);
  const text = plain?.trim() ?? "";
  return !instrumental && (text || cues.length) ? { kind: "found", synced: cues, plain: text } : NONE;
}

function cooldown(env: LyricsEnv, header: string | null) {
  if (!header) return;
  const until = /^\d+$/.test(header) ? Date.now() + Number(header) * 1_000 : Date.parse(header);
  if (Number.isSafeInteger(until)) retryUntil.set(env, Math.max(retryUntil.get(env) ?? 0, until));
}

function cachePolicy(headers: Headers, previous?: CachedLyrics) {
  const policy = headers.get("cache-control") ?? previous?.policy ?? "";
  const tag = headers.get("etag") ?? previous?.tag ?? "";
  const directives = new Map(policy.toLowerCase().split(",").map((part) => {
    const [name, value] = part.trim().split("=", 2);
    return [name?.trim(), value?.trim()] as const;
  }));
  if (directives.has("no-store") || headers.get("vary")?.split(",").some((v) => v.trim() === "*")
    || !/^"[\x21\x23-\x7e]{0,256}"$/.test(tag)) return;
  const maxAge = /^(?:"(\d+)"|(\d+))$/.exec(directives.get("max-age") ?? "");
  const seconds = Number(maxAge?.[1] ?? maxAge?.[2] ?? "0");
  const now = Date.now();
  const age = Math.max(0, Number(headers.get("age")) || 0, (now - Date.parse(headers.get("date") ?? "")) / 1_000 || 0);
  const after = now + (directives.has("no-cache") ? 0 : Math.max(0, Math.min(seconds, 86_400) - age) * 1_000);
  return { policy, tag, after };
}

/** Revalidate only within the display that owns the response. */
export function fetchLyricsForDisplay(env: LyricsEnv, track: string): Promise<DisplayLyrics> {
  const read = async (previous?: CachedLyrics): Promise<DisplayLyrics> => {
    if (!lyricsEnabled(env) || !TRACK_ID.test(track) || Date.now() < (retryUntil.get(env) ?? 0)) return { lyrics: UNAVAILABLE };
    try {
      const { base, headers } = nntuneApi(env);
      if (previous) headers["if-none-match"] = previous.tag;
      const signal = AbortSignal.timeout(4_000);
      const response = await fetch(new URL(`/v1/tracks/${track}/lyrics`, base), {
        headers, redirect: "manual", cache: "no-store", signal,
      });
      const validated = response.status === 304 ? previous : undefined;
      if (!validated && response.status !== 200 && response.status !== 404) {
        void response.body?.cancel().catch(() => {});
        if (response.status === 429) cooldown(env, response.headers.get("retry-after"));
        return { lyrics: UNAVAILABLE };
      }
      let lyrics = validated?.lyrics;
      if (!lyrics) {
        const bytes = await boundedBody(response, MAX_BODY_BYTES, signal);
        if (!bytes) {
          void response.body?.cancel().catch(() => {});
          return { lyrics: UNAVAILABLE };
        }
        const data = JSON.parse(new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(bytes));
        if (response.status === 404) {
          return { lyrics: data?.error === "lyrics_not_found" || data?.error === "lyrics_removed" ? NONE : UNAVAILABLE };
        }
        lyrics = decode(data, track);
      }
      const cache = cachePolicy(response.headers, validated);
      return cache
        ? { lyrics, refresh: { after: cache.after, read: () => read({ lyrics, ...cache }) } }
        : { lyrics };
    } catch {
      return { lyrics: UNAVAILABLE };
    }
  };
  return read();
}

export async function fetchLyrics(env: LyricsEnv, track: string): Promise<Lyrics> {
  return (await fetchLyricsForDisplay(env, track)).lyrics;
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
  initial: PlaybackPosition | null, load: (track: string) => Promise<DisplayLyrics>, read: () => Promise<PlaybackPosition | null>,
  edit: (text: string, initial: boolean) => Promise<boolean>, until: number, wait = delay,
): Promise<void> {
  if (!initial) return void await edit(NO_LYRICS, true);
  let display = await load(initial.track);
  const { lyrics } = display;
  if (lyrics.kind !== "found" || !lyrics.synced.length) return void await edit(lyricPreview(lyrics, initial.positionMs), true);
  let shown: string | undefined;
  while (Date.now() < until) {
    const current = await read();
    const ended = current?.track !== initial.track;
    if (!ended && shown !== undefined && display.refresh && Date.now() >= display.refresh.after) display = await display.refresh.read();
    const text = ended ? "Playback moved on. Press Lyrics on the card for the current song."
      : lyricPreview(display.lyrics, current.positionMs);
    if (text !== shown && !await edit(text, shown === undefined)) return;
    if (ended || display.lyrics.kind !== "found" || !display.lyrics.synced.length) return;
    shown = text;
    await wait(1_500);
  }
}
