# Read whether a stored staging player exited

`promote` refuses a release when Cloudflare has no record for a known staging player (see TWO Music in
[production-deploy.md](production-deploy.md)). This read answers two questions about that player without starting it:

- Is it one of staging's slots 1 to 3?
- Does the runtime say that its container is not running now?

**It has never run against Cloudflare.** Running it uploads to staging, so it needs Engineering's approval first. `promote` does
not accept its verdict. Accepting it would be a separate reviewed change to the promotion rule.

## Why it is a separate entry

Waking the real `MusicBot` is not a read. Its constructor arms an alarm one second ahead. If the stored session outlived its
container, that alarm deletes the session, releases the lease and cleans up the player card in Discord. If the container runs,
the constructor attaches to it.

[`player-exit.ts`](../wrangler/staging/player-exit.ts) serves the same source with that class replaced by one that only reads.
It cannot start, stop or call a container. No route or URL reaches it. The caller uses the `PlayerExit` entrypoint through a
service binding.

## What the verdict means

[`player-exit-check.ts`](../wrangler/staging/player-exit-check.ts) reads twice and returns `exited: true` only when both readings
are complete and equal. Otherwise it gives one reason:

| Reason | Meaning |
| --- | --- |
| `absent` | Cloudflare does not list the player, or its object holds no run. |
| `unavailable` | The call failed or timed out, staging has no guild ID, or the object has no container runtime. |
| `stale` | The answer belongs to another request, or both readings took more than 30 seconds. |
| `wrong version` | Something other than the uploaded reader answered. |
| `wrong player` | The IDs were compared, and the player is not slot 1, 2 or 3 of the guild in `MUSIC_GUILD_ID`. |
| `running` | The container is up. |
| `ambiguous` | The container is down, but a session, an alarm, the SDK state or the pool is not settled. |
| `changed` | The two readings differ. |

Only `wrong player` is a proven mismatch. Every other refusal leaves open which player it is.

## Limits

- `running` follows Cloudflare's documentation. It was checked with local workerd and Docker, not on Cloudflare.
- The verdict holds for the time of the read. Any later upload with a pool above 0 ends it.
- The upload changes staging's serving version and restarts its Music objects. `GuildMusic` is unchanged, so its own pending
  alarms still run. A pending player alarm fails and is retried, so keep the reader up only for the read.

## Run it

Nothing else may upload staging Music between steps 1 and 4. A command in a shell is outside the `deploy-music` concurrency
group, so hold merges to `main` and Music dispatches first. Run from `wrangler/` with a staging token.

1. Save the serving version: `npx wrangler deployments status --config music.wrangler.toml --env staging --json`.
2. Upload the reader. `--containers-rollout=none` leaves the container application alone. The output ends with the version ID.

   ```sh
   npx wrangler deploy staging/player-exit.ts --config music.wrangler.toml --env staging --keep-vars \
     --containers-rollout=none --var MUSIC_POOL_SIZE:0 --var MUSIC_SMOKE_EXPIRES_AT:0
   ```

3. Bind a local caller to the reader in `/tmp/player-exit.toml`, then ask. `KNOWN` holds the IDs with `hasStoredData` from
   Cloudflare's list of the namespace's objects, separated by commas.

   ```toml
   name = "player-exit-caller"
   compatibility_date = "2026-09-29"
   services = [{ binding = "PLAYER_EXIT", service = "two-music-staging", entrypoint = "PlayerExit", remote = true }]
   ```

   ```sh
   PLAYER= VERSION= KNOWN= node -e '(async () => {
     const { getPlatformProxy } = await import("wrangler");
     const { playerExit } = await import("./staging/player-exit-check.ts");
     const { PLAYER: player, VERSION: version, KNOWN } = process.env;
     const { env, dispose } = await getPlatformProxy({ configPath: "/tmp/player-exit.toml" });
     console.log(await playerExit(env.PLAYER_EXIT, { player, version, known: KNOWN.split(",") }));
     await dispose();
   })()'
   ```

4. Put the saved version back, whatever the verdict:
   `npx wrangler versions deploy <saved version ID>@100% --config music.wrangler.toml --env staging --yes`.
