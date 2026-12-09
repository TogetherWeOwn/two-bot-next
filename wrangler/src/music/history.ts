import { readback } from "./autoplay.ts";
import type { MusicEnv } from "./guild.ts";
import type { Press } from "./interactions.ts";

const RECORDING = /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/;
const SOURCES = new Set(["queue", "similar", "radio"]);
const MAX_SONGS = 200;
/** A played song as the card's History view takes it. */
export type HistorySong = { recording_mbid: string; requester_user_id: string | null; source: string };

function callback(env: MusicEnv, guild_id: string, route: "history" | "channel-members", body: object, signal: AbortSignal) {
  if (env.MUSIC_HISTORY !== "1" || !env.TWO_BOT || guild_id !== env.MUSIC_GUILD_ID) return;
  return readback({ callback: env.TWO_BOT, secret: env.MUSIC_CONTROL_HMAC ?? "" }, route, { guild_id, ...body }, signal);
}

export async function canManageQueue(env: MusicEnv, press: Press, signal: AbortSignal) {
  const { guild, channel, roles, permissions, user } = press;
  const manageServer = (1n << 5n) | (1n << 3n); // Manage Server or Administrator
  if ((BigInt(permissions) & manageServer) !== 0n || (env.MUSIC_DJ_ROLE_ID && roles.includes(env.MUSIC_DJ_ROLE_ID))) return true;
  const response = await callback(env, guild, "channel-members", { channel_id: channel }, signal);
  if (!response?.ok) return (await response?.body?.cancel(), false);
  const { user_ids } = await response.json<{ user_ids: unknown }>();
  return Array.isArray(user_ids) && user_ids.length === 1 && user_ids[0] === user;
}

export const historyRequest = (env: MusicEnv, guild: string, operation: object, signal: AbortSignal) =>
  callback(env, guild, "history", { operation }, signal);

/** The guild's recent plays, newest first, cut to what the container needs. Undefined when unreadable. */
export async function historySongs(env: MusicEnv, guild: string, signal: AbortSignal): Promise<HistorySong[] | undefined> {
  const response = await historyRequest(env, guild, { action: "recent" }, signal);
  if (!response?.ok) return;
  const rows = await response.json<Partial<HistorySong>[]>();
  const songs = Array.isArray(rows) ? rows.map(({ recording_mbid, requester_user_id, source }) => ({
    recording_mbid: recording_mbid!, requester_user_id: requester_user_id ?? null, source: source! })) : [];
  if (songs.length > MAX_SONGS || !songs.every((song) => RECORDING.test(song.recording_mbid) && SOURCES.has(song.source)
    && (song.requester_user_id === null || /^[1-9]\d{0,19}$/.test(song.requester_user_id)))) return;
  return signal.aborted ? undefined : songs;
}
