// Asks the served player exit reader about one player, for scripts/music-player-exit.py. Takes { player, version, known }
// as JSON on stdin. The last line it prints is the verdict, which holds no ID.
import { text } from "node:stream/consumers";
import { setTimeout } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { getPlatformProxy } from "wrangler";
import { playerExit } from "./player-exit-check.ts";

const SERVING_MS = 60_000;

const ask = JSON.parse(await text(process.stdin));
const { env, dispose } = await getPlatformProxy({ configPath: fileURLToPath(new URL("player-exit-caller.toml", import.meta.url)), persist: false });
const end = Date.now() + SERVING_MS;
let verdict = await playerExit(env.PLAYER_EXIT, ask);
// A new version does not serve everywhere at once, and until it does the old one answers or no reader does.
while (!verdict.exited && ["unavailable", "wrong version"].includes(verdict.reason) && Date.now() < end) {
  await setTimeout(2_000);
  verdict = await playerExit(env.PLAYER_EXIT, ask);
}
await dispose();
console.log(JSON.stringify(verdict));
