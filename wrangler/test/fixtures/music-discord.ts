/** Permission bits a member needs in a room to use music: View Channel, Connect, Use Application Commands. */
export const USE_MUSIC = (1n << 10n) | (1n << 20n) | (1n << 31n);

type Overwrite = { id: string; type: 0 | 1; allow: string; deny: string };
export type Discord = {
  guild: string;
  /** The room each member is in. A member absent here is in no room. */
  voice: Record<string, string | null>;
  /** Each member's roles. Members absent here hold only @everyone. */
  roles?: Record<string, string[]>;
  /** Discord communication_disabled_until timestamps by member. */
  timeout?: Record<string, string>;
  overwrites?: Record<string, Overwrite[]>;
  /** Rooms that belong to another server. */
  elsewhere?: Record<string, string>;
  /** Discord answers every permission read with 503; voice states still answer. */
  down?: boolean;
};
export const deny = (id: string, type: 0 | 1, bits = USE_MUSIC): Overwrite => ({ id, type, allow: "0", deny: String(bits) });
export const allow = (id: string, type: 0 | 1, bits = USE_MUSIC): Overwrite => ({ id, type, allow: String(bits), deny: "0" });

/** The synthetic Discord's answer to a read, or undefined for a request that is not one of the start checks. */
export function discordAnswer(input: string | URL, { guild, voice, timeout = {}, roles = {}, overwrites = {}, elsewhere = {}, down }: Discord): Response | undefined {
  const { origin, pathname } = new URL(input);
  if (origin !== "https://discord.com") return;
  const path = pathname.replace("/api/v10", "");
  const user = path.split("/").at(-1)!;
  if (path === `/guilds/${guild}/voice-states/${user}`) {
    return voice[user] ? Response.json({ user_id: user, channel_id: voice[user] }) : Response.json({ code: 10065 }, { status: 404 });
  }
  if (down) return new Response(null, { status: 503 });
  if (path === `/guilds/${guild}`) return Response.json({ owner_id: "1", roles: [{ id: guild, permissions: String(USE_MUSIC) }] });
  if (path === `/guilds/${guild}/members/${user}`) return Response.json({ roles: roles[user] ?? [], communication_disabled_until: timeout[user] ?? null });
  if (path === `/channels/${user}`) return Response.json({ guild_id: elsewhere[user] ?? guild, permission_overwrites: overwrites[user] ?? [] });
}
