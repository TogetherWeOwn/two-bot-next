import { emojiInventory } from "./card.ts";
import type { MusicEnv } from "./guild.ts";

/** Ephemeral replies that are a Components V2 container: Seek Controls and the lyrics views. */
export const PANEL_FLAGS = 64 | (1 << 15);
/** Discord's cap on the text of one message across all its text displays. */
export const PANEL_TEXT_UNITS = 4_000;

/** What a panel borrows from the card it was opened on: its colour, song header and cover. */
export type CardLook = { accent?: number; header?: string; cover?: string };

// The card's heading is `## <title>` (after a loop icon when looping), then the artists, then `-# <length>`
// or `-# <position> / <length>` while paused (music-core card.rs `player_text`).
const HEADING = /^## (?:<a?:\w+:\d+> )?(.+)$/;
const LENGTH = /^-# (?:\d+:\d\d(?::\d\d)? \/ )?(\d+:\d\d(?::\d\d)?)$/;

/** The look of the card message a menu was used on. Everything here is already on that public card. */
export function cardLook(message: unknown): CardLook {
  const card = (message as Record<string, any> | undefined)?.components?.[0];
  const section = Array.isArray(card?.components) ? card.components.find((part: any) => part?.type === 9) : undefined;
  const text = section?.components?.[0]?.content;
  const [title, artist, time] = typeof text === "string" ? text.split("\n") : [];
  const heading = HEADING.exec(title ?? ""), length = LENGTH.exec(time ?? "");
  const accent: unknown = card?.accent_color, cover: unknown = section?.accessory?.media?.url;
  return {
    ...(typeof accent === "number" && Number.isInteger(accent) && accent >= 0 && accent <= 0xffffff ? { accent } : {}),
    ...(heading && artist !== undefined && length ? { header: `### ${heading[1]}\n${artist}\n-# ${length[1]}` } : {}),
    ...(typeof cover === "string" && cover.length <= 2_048 && cover.startsWith("https://") ? { cover } : {}),
  };
}

export function container(parts: object[], accent?: number): object {
  return { type: 17, ...(accent === undefined ? {} : { accent_color: accent }), components: parts };
}

const SEEK = [["seek_back", "SeekBack10", "Back 10 seconds"], ["seek_forward", "SeekForward30", "Forward 30 seconds"]] as const;

/** Back 10 and Forward 30: icon-only when this player's application has the icons, labelled otherwise. */
export function seekRow(env: MusicEnv, identity: number, marker: string, revision: string): object {
  const icons = emojiInventory(env, identity);
  return { type: 1, components: SEEK.map(([action, icon, label]) => ({ type: 2, style: 2, custom_id: `twm:${marker}:${revision}:${action}`,
    ...(icons[icon] ? { emoji: { id: icons[icon], name: icon } } : { label }) })) };
}

/** The ephemeral reply to the Player options menu's Seek Controls entry. */
export function seekPanel(env: MusicEnv, identity: number, marker: string, revision: string, accent?: number) {
  // Euphony sends this one silently; its Lyrics reply is not.
  return { flags: PANEL_FLAGS | (1 << 12), components: [container([seekRow(env, identity, marker, revision)], accent)], allowed_mentions: { parse: [] } };
}

/** A lyrics view: the song header and cover, a separator, one text display per part, and the seek buttons when asked. */
export function lyricsPanel(env: MusicEnv, identity: number, press: string, look: CardLook, parts: readonly string[], seek: boolean): object[] {
  const text = (content: string) => ({ type: 10, content });
  const [, marker = "", revision = ""] = press.split(":");
  const header = look.header === undefined ? [] : [
    look.cover ? { type: 9, components: [text(look.header)], accessory: { type: 11, media: { url: look.cover } } } : text(look.header),
    { type: 14 },
  ];
  return [container([...header, ...parts.map(text), ...(seek ? [seekRow(env, identity, marker, revision)] : [])], look.accent)];
}
