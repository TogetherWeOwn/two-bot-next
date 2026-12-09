import { boundedBody } from "./control.ts";
import { nntuneApi, type NntuneEnv } from "./nntune.ts";

const TRACK_ID = /^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/i;
const MAX_BODY_BYTES = 64 * 1024;
const REVALIDATE_MS = 60_000;
// Leave space for mention neutralization within the deferred transport's 2,000-unit cap.
const MAX_PAGE_UNITS = 1_600;
export const MAX_LYRICS_PAGES = 83; // Escaping can at most double the bounded response.
export const LYRICS_UNAVAILABLE = "Lyrics unavailable right now";
export const NO_LYRICS = "No lyrics for this song";

type Cue = { tMs: number; text: string };
type Found = { kind: "found"; lines: Cue[]; plain: string };
export type Lyrics = Found | { kind: "none" } | { kind: "unavailable" };
type DisplayLyrics = { lyrics: Lyrics; refresh?: { after: number; read: () => Promise<DisplayLyrics> } };
type ValidatedLyrics = { lyrics: Found; tag: string };
export type LyricsEnv = NntuneEnv & { TWO_MUSIC_LYRICS_ENABLED?: string };
export type PlaybackPosition = { track: string; positionMs: number; durationMs: number | null };
const NONE = { kind: "none" } as const;
const UNAVAILABLE = { kind: "unavailable" } as const;
// Retry-After is shared by displays on this binding within the current isolate.
const retryUntil = new WeakMap<LyricsEnv, number>();

export function lyricsEnabled(env: Pick<LyricsEnv, "TWO_MUSIC_LYRICS_ENABLED">): boolean {
  return env.TWO_MUSIC_LYRICS_ENABLED === "1";
}

/** Reuses /control status, which reads the same queue position as the card clock. */
export function playbackPosition(status: unknown): PlaybackPosition | null {
  const { current, position_ms: positionMs, duration_ms: durationMs = null } = (status ?? {}) as Record<string, unknown>;
  if (current === null && positionMs === null) return null;
  if (typeof current !== "string" || !TRACK_ID.test(current) || typeof positionMs !== "number"
    || !Number.isSafeInteger(positionMs) || positionMs < 0
    || !(durationMs === null || (typeof durationMs === "number" && Number.isSafeInteger(durationMs) && durationMs > 0))) throw Error("invalid playback position");
  return { track: current.toLowerCase(), positionMs, durationMs };
}

// The 200 body of NNTune's getTrackLyrics (nntunev2 workers/api/openapi.yaml).
// Its boolean `synced` only says whether `lines` is non-empty.
function decode(data: unknown, track: string): Lyrics {
  const { trackId, source, instrumental, lines, plain } = (data ?? {}) as Record<string, unknown>;
  if (trackId !== track || source !== "lrclib" || typeof instrumental !== "boolean"
    || !(plain === null || typeof plain === "string") || !Array.isArray(lines)) throw Error("invalid lyrics response");
  const cues: Cue[] = [];
  for (const cue of lines) {
    if (!cue || !Number.isSafeInteger(cue.tMs) || cue.tMs < 0 || typeof cue.text !== "string") {
      throw Error("invalid lyrics cue");
    }
    if (cue.text.trim()) cues.push({ tMs: cue.tMs, text: cue.text });
  }
  cues.sort((a, b) => a.tMs - b.tMs);
  const text = plain?.trim() ?? "";
  return !instrumental && (text || cues.length) ? { kind: "found", lines: cues, plain: text } : NONE;
}

function cooldown(env: LyricsEnv, header: string | null) {
  if (!header) return;
  const until = /^\d+$/.test(header) ? Date.now() + Number(header) * 1_000 : Date.parse(header);
  if (Number.isSafeInteger(until)) retryUntil.set(env, Math.max(retryUntil.get(env) ?? 0, until));
}

function reusableTag(headers: Headers, previousTag?: string): string | undefined {
  const tag = headers.get("etag") ?? previousTag;
  if (!tag || !/^"[\x21\x23-\x7e]{0,256}"$/.test(tag) || (previousTag && tag !== previousTag)) return;
  const directives = headers.get("cache-control")?.toLowerCase().split(",");
  if (directives?.some((part) => part.split("=", 1)[0]?.trim() === "no-store")
    || headers.get("vary")?.split(",").some((part) => part.trim() === "*")) return;
  return tag;
}

/** Revalidate only within the display that owns the response. */
export function fetchLyricsForDisplay(env: LyricsEnv, track: string): Promise<DisplayLyrics> {
  const id = track.toLowerCase();
  const read = async (previous?: ValidatedLyrics): Promise<DisplayLyrics> => {
    if (!lyricsEnabled(env) || !TRACK_ID.test(id) || Date.now() < (retryUntil.get(env) ?? 0)) return { lyrics: UNAVAILABLE };
    try {
      const { base, headers } = nntuneApi(env);
      if (previous) headers["if-none-match"] = previous.tag;
      const signal = AbortSignal.timeout(4_000);
      const after = Date.now() + REVALIDATE_MS;
      const response = await fetch(new URL(`/v1/tracks/${id}/lyrics`, base), {
        headers, redirect: "manual", cache: "no-store", signal,
      });
      const validated = response.status === 304 ? previous : undefined;
      if (!validated && response.status !== 200 && response.status !== 404) {
        void response.body?.cancel().catch(() => {});
        if (response.status === 429) cooldown(env, response.headers.get("retry-after"));
        else console.warn("music_lyrics_http_error", response.status);
        return { lyrics: UNAVAILABLE };
      }
      let lyrics: Lyrics | undefined = validated?.lyrics;
      if (!lyrics) {
        const bytes = await boundedBody(response, MAX_BODY_BYTES, signal);
        if (!bytes) {
          void response.body?.cancel().catch(() => {});
          throw Error("lyrics body unavailable");
        }
        const data = JSON.parse(new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(bytes));
        if (response.status === 404) {
          if (data?.error === "lyrics_not_found" || data?.error === "lyrics_removed") return { lyrics: NONE };
          // NNTune's admin switch is off: no lookup ran, so the song may still have lyrics.
          if (data?.error === "lyrics_disabled") {
            console.warn("music_lyrics_disabled");
            return { lyrics: UNAVAILABLE };
          }
          throw Error("invalid lyrics error response");
        }
        lyrics = decode(data, id);
      }
      if (lyrics.kind !== "found" || !lyrics.lines.length) return { lyrics };
      // Recheck the takedown decision on the same schedule regardless of HTTP freshness.
      const tag = reusableTag(response.headers, validated?.tag);
      return { lyrics, refresh: { after, read: () => read(tag ? { lyrics, tag } : undefined) } };
    } catch {
      console.warn("music_lyrics_response_unavailable");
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

/** What a lyrics panel shows below the song header: one text display per part, with the seek buttons when `seek`. */
export type Shown = { parts: string[]; seek: boolean };

/** The full text of a song, or why there is none, cut to `limit` escaped units (Discord caps a message's text at 4,000). */
export function lyricText(lyrics: Lyrics, limit: number): string {
  if (lyrics.kind !== "found") return lyrics.kind === "none" ? NO_LYRICS : LYRICS_UNAVAILABLE;
  return clip(lyrics.plain || lyrics.lines.map((cue) => cue.text).join("\n"), limit);
}

/** The Lyrics view: this song's text, once. */
export async function showLyrics(
  initial: PlaybackPosition | null, load: (track: string) => Promise<DisplayLyrics>, edit: (shown: Shown, initial: boolean) => Promise<boolean>, limit: number,
): Promise<void> {
  const text = initial ? lyricText((await load(initial.track)).lyrics, limit) : NO_LYRICS;
  await edit({ parts: ["-# Lyrics:", text], seek: true }, true);
}

export function lyricPages(lyrics: Lyrics): string[] {
  if (lyrics.kind !== "found") return [lyrics.kind === "none" ? NO_LYRICS : LYRICS_UNAVAILABLE];
  const text = lyrics.plain || lyrics.lines.map((cue) => cue.text).join("\n");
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

const SYNCED = "-# Synced lyrics";
const MOVED_ON = "Playback moved on. Open Synced lyrics again for the current song.";
const LINE_UNITS = 300;
const BAR_CELLS = 34;
// Lines are edited as they change; the elapsed time and bar only this often, which keeps a long song well under Discord's edit limits.
const CLOCK_EDIT_MS = 5_000;

/** m:ss, or h:mm:ss from an hour on, as the card shows a length. */
function clock(ms: number): string {
  const seconds = Math.floor(ms / 1_000), pad = (n: number) => String(n).padStart(2, "0");
  return seconds >= 3_600 ? `${Math.floor(seconds / 3_600)}:${pad(Math.floor(seconds / 60) % 60)}:${pad(seconds % 60)}` : `${Math.floor(seconds / 60)}:${pad(seconds % 60)}`;
}

/**
 * The synced view at `positionMs`: the line before, the current line, the next line and two after it, then the elapsed
 * time, a 34-cell bar and the length. Songs with plain text only show the full text, like Lyrics.
 */
export function syncedView(lyrics: Lyrics, positionMs: number, durationMs: number | null, limit: number): Shown {
  if (lyrics.kind !== "found") return { parts: [SYNCED, lyricText(lyrics, limit)], seek: false };
  if (!lyrics.lines.length) return { parts: ["-# Lyrics:", lyricText(lyrics, limit)], seek: true };
  const next = lyrics.lines.findIndex((cue) => cue.tMs > positionMs);
  const now = (next === -1 ? lyrics.lines.length : next) - 1;
  const at = (index: number, prefix = "") => lyrics.lines[index] ? prefix + clip(lyrics.lines[index]!.text, LINE_UNITS) : "";
  const window = [SYNCED, at(now - 1, "-# "), at(now, "## "), at(now + 1, "### "), at(now + 2), at(now + 3)].filter(Boolean).join("\n");
  if (durationMs === null) return { parts: [window], seek: false };
  const elapsed = Math.min(positionMs, durationMs), filled = Math.round(elapsed / durationMs * BAR_CELLS);
  return { parts: [window, `-# ${clock(elapsed)} ${"=".repeat(filled)}${"-".repeat(BAR_CELLS - filled)} ${clock(durationMs)}`], seek: false };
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
  edit: (shown: Shown, initial: boolean) => Promise<boolean>, until: number, limit: number, wait = delay,
): Promise<void> {
  if (!initial) return void await edit({ parts: [SYNCED, NO_LYRICS], seek: false }, true);
  let display = await load(initial.track);
  let shown: string | undefined, lastBar: string | undefined, editedAt = 0;
  while (Date.now() < until) {
    let current = await read();
    if (Date.now() >= until) return;
    if (current?.track === initial.track && shown !== undefined && display.refresh && Date.now() >= display.refresh.after) {
      display = await display.refresh.read();
      if (display.lyrics.kind === "found") current = await read();
    }
    if (Date.now() >= until) return;
    const live = current?.track === initial.track ? current : undefined;
    const view = live ? syncedView(display.lyrics, live.positionMs, live.durationMs ?? initial.durationMs, limit) : { parts: [SYNCED, MOVED_ON], seek: false };
    const changed = view.parts[0] !== shown || (view.parts.length > 1 && Date.now() - editedAt >= CLOCK_EDIT_MS && view.parts[1] !== lastBar);
    if (changed && !await edit(view, shown === undefined)) return;
    if (!live || display.lyrics.kind !== "found" || !display.lyrics.lines.length) return;
    if (changed) [shown, lastBar, editedAt] = [view.parts[0], view.parts[1], Date.now()];
    await wait(1_500);
  }
}
