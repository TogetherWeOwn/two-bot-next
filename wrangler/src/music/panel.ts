import { emojiInventory } from "./card.ts";
import type { MusicEnv } from "./guild.ts";

/** Ephemeral replies that are a Components V2 container: Seek Controls and the lyrics views. */
export const PANEL_FLAGS = 64 | (1 << 15);

/** The accent of the card a panel was opened from, so the panel matches it. */
export function cardAccent(message: unknown): number | undefined {
  const accent = (message as { components?: { accent_color?: unknown }[] } | undefined)?.components?.[0]?.accent_color;
  return typeof accent === "number" && Number.isInteger(accent) && accent >= 0 && accent <= 0xffffff ? accent : undefined;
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
  return { flags: PANEL_FLAGS, components: [container([seekRow(env, identity, marker, revision)], accent)], allowed_mentions: { parse: [] } };
}
