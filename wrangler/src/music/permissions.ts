import { readBoundedText } from "../stream-read.ts";

const ADMINISTRATOR = 1n << 3n;
const VIEW_CHANNEL = 1n << 10n;
const READ_MESSAGE_HISTORY = 1n << 16n;
const CONNECT = 1n << 20n;
const USE_APPLICATION_COMMANDS = 1n << 31n;
/** Permission to use music in a room: open it, join it, and use app commands there. */
const USE_MUSIC = VIEW_CHANNEL | CONNECT | USE_APPLICATION_COMMANDS;
const ALL = (1n << 64n) - 1n;
const READ_BYTES = 1024 * 1024;

type Overwrite = { id: string; type: number; allow: string; deny: string };

/** What `user` may do in `channel`, from Discord's own guild, channel and member objects. Throws on any other shape. */
export function channelPermissions(guild: string, user: string, server: Record<string, unknown>, channel: Record<string, unknown>,
  member: Record<string, unknown>): bigint {
  if (server.owner_id === user) return ALL;
  const held = new Set([guild, ...(member.roles as string[])]);
  let permissions = 0n;
  for (const role of server.roles as { id: string; permissions: string }[]) {
    if (held.has(role.id)) permissions |= BigInt(role.permissions);
  }
  if (permissions & ADMINISTRATOR) return ALL;
  const overwrites = channel.permission_overwrites as Overwrite[];
  const apply = (list: Overwrite[]) => {
    let allow = 0n;
    let deny = 0n;
    for (const overwrite of list) {
      allow |= BigInt(overwrite.allow);
      deny |= BigInt(overwrite.deny);
    }
    permissions = (permissions & ~deny) | allow;
  };
  apply(overwrites.filter((overwrite) => overwrite.type === 0 && overwrite.id === guild));
  apply(overwrites.filter((overwrite) => overwrite.type === 0 && overwrite.id !== guild && held.has(overwrite.id)));
  apply(overwrites.filter((overwrite) => overwrite.type === 1 && overwrite.id === user));
  const until = member.communication_disabled_until;
  if (until != null) {
    if (typeof until !== "string" || !Number.isFinite(Date.parse(until))) throw Error("invalid member timeout");
    if (Date.parse(until) > Date.now()) return permissions & (VIEW_CHANNEL | READ_MESSAGE_HISTORY);
  }
  return permissions;
}

/** Why `user` may not start music in `channel` now: 403 without permission there, 503 when Discord can't confirm it. */
export async function musicRefusal(token: string, guild: string, channel: string, user: string, signal: AbortSignal): Promise<403 | 503 | undefined> {
  const read = async (path: string): Promise<Record<string, unknown> | null> => {
    const response = await fetch(`https://discord.com/api/v10${path}`, {
      headers: { authorization: `Bot ${token}` }, redirect: "manual", signal,
    });
    if (response.status !== 200) {
      await response.body?.cancel();
      if (response.status === 404) return null;
      throw Error(`discord answered ${response.status}`);
    }
    return JSON.parse(await readBoundedText(response, READ_BYTES) ?? "");
  };
  try {
    const [room, server, member] = await Promise.all([
      read(`/channels/${channel}`), read(`/guilds/${guild}`), read(`/guilds/${guild}/members/${user}`)]);
    if (!room || !server || !member || room.guild_id !== guild) return 403;
    return (channelPermissions(guild, user, server, room, member) & USE_MUSIC) === USE_MUSIC ? undefined : 403;
  } catch {
    return 503;
  }
}
