# Read whether a stored staging player exited

`promote` refuses a release when Cloudflare has no record for a known staging player (see TWO Music in
[production-deploy.md](production-deploy.md)). This read answers two questions about that player without starting it:

- Is it one of staging's slots 1 to 3?
- Does the runtime say that its container is not running now?

**The read is blocked.** Serving the reader can destroy an alarm of the player, and a destroyed alarm can read as an exit. The
script refuses before its first call until a reviewed change removes that reason. It has never run against Cloudflare, and
`promote` does not accept its verdict.

## Why the read is blocked

A player's alarm is its own pending work, such as ending a session that outlived its container. If one comes due while the reader
serves, the reader must not run it and must not arm it again. It can only fail it. These results come from local workerd with the
real `MusicBot`, not from Cloudflare:

- **The alarm can be lost.** The runtime deletes an alarm after its seventh failed attempt, about two and a half minutes after it
  was due. Failures under the saved version count too, so the reader's first failure can be the last one. A read of five seconds
  lost an alarm that way. A shorter read or a faster restore therefore does not make it safe.
- **Restoring the version does not bring it back.** The session and lease that it would have ended stayed behind until `GuildMusic`
  ended the expired lease, which woke the real player. Nothing guarantees such a wake, so the script does not count on one.
- **The verdict can turn positive after the loss.** A deleted alarm reads the same as no alarm. A stopped player without a session
  went from `ambiguous` to `exited` at that moment. A stored session or an unsettled SDK state still reads `ambiguous`.
- **An unsettled player can look exited.** This needs a stopped player without a session that has a row in the SDK's
  `container_schedules` table, which the reader does not read. `MusicBot` never writes such a row. In every other stored state that
  reads `exited`, the lost alarm had nothing left to do.

No reader can keep the alarm without writing. A handler that fails loses it after the last attempt. One that returns uses it up at
once. One that waits hides it, because a running alarm reads as none. A class without a handler loses it at once.

## Ways to get current proof

From the least invasive to the most. Each needs Engineering's decision.

1. **Cloudflare's own record of the instance.** Ask Cloudflare support why the stored player has none and what its last state was.
   This touches nothing in staging, and `promote` already accepts such a record.
2. **Only the slot, from a separate Worker.** A one-off Worker bound to staging's player namespace can compare the ID with slots 1
   to 3. In a local prototype it woke no player, stored nothing and left staging Music's version alone. It does not say whether the
   player exited.
3. **A reader that hands alarms to the real player.** In a local prototype the real `MusicBot` ran each due alarm, also on its seventh
   attempt, and the verdict waited for it. This is not a read alone, because the player then does its own cleanup, Discord included.
   It has to be built from the saved version's source and served by a workflow in the `deploy-music` concurrency group. Whether a
   deploy that interrupts an alarm uses up an attempt is unknown, as it is for every Music release.

## Why it is a separate entry

Waking the real `MusicBot` is not a read. Its constructor arms an alarm one second ahead. If the stored session outlived its
container, that alarm deletes the session, releases the lease and cleans up the player card in Discord. If the container runs,
the constructor attaches to it.

[`player-exit.ts`](../wrangler/staging/player-exit.ts) serves the same source with that class replaced by one that only reads.
It cannot start, stop or call a container. No route or URL reaches it. The caller uses the `PlayerExit` entrypoint through a
service binding.

## What the verdict means

[`player-exit-check.ts`](../wrangler/staging/player-exit-check.ts) reads twice and returns `exited: true` only when both readings
are valid, complete and equal. Otherwise it gives one reason:

| Reason | Meaning |
| --- | --- |
| `wrong player` | Both readings compared the IDs, and the player is not slot 1, 2 or 3 of the guild in `MUSIC_GUILD_ID`. |
| `running` | The container is up. |
| `invalid` | A reading is malformed or contradicts itself, such as slot 4, slot `"1"` or a slot whose object has another ID. |
| `absent` | Cloudflare does not list the player, or its object holds no run. |
| `unavailable` | The call failed or timed out, staging has no guild ID, or the object has no container runtime. |
| `stale` | The answer belongs to another request, or both readings took more than 30 seconds. |
| `wrong version` | Something other than the uploaded reader answered. |
| `ambiguous` | The container is down, but a session, an alarm, the SDK state or the pool is not settled. |
| `changed` | The two readings differ. |

Only `wrong player` is a proven mismatch. `invalid` says that the evidence is bad, not that the player is another one.

## Run it

`read` refuses today, whatever approval you have. These steps apply once the block is removed. Do not upload the reader by hand.

[`music-player-exit.py`](../wrangler/scripts/music-player-exit.py) does the whole read. It prints the verdict or a refusal, and
never an ID.

1. Get these from Engineering: approval, a staging token, the player's object ID and the version ID to restore. Tell the team
   that Music releases and the production `drain` action are unavailable until step 4.
2. Note which of these workflows are active, switch them off, and wait until none has an unfinished run. The script checks this
   but does not change it.

   ```sh
   for name in deploy-music-auto deploy-music-production deploy-music-staging music-staging-b3-probe; do
     gh workflow disable "$name.yml"
   done
   ```

3. Run the read from `wrangler/`, with `CLOUDFLARE_ACCOUNT_ID` and `CLOUDFLARE_API_TOKEN` set for staging. The journal is a
   private file that holds the version IDs until staging is proven restored. Keep it outside the repository.

   ```sh
   read -rsp 'Player ID: ' PLAYER && read -rsp 'Saved version ID: ' SAVED_VERSION && export PLAYER SAVED_VERSION
   python3 scripts/music-player-exit.py read --journal ~/music-player-exit.json; echo "exit $?"
   ```

4. After exit code 0 or 1, enable the workflows that were active. After exit code 3, leave them off and see below.

| Exit code | Meaning |
| --- | --- |
| 0 | The player exited, and staging serves the saved version at pool 0. |
| 1 | Refused. Staging is unchanged or serves the saved version again. |
| 3 | Staging is not proven restored. |

The script uploads nothing unless the workflows are off and idle, staging serves exactly the saved version, that version has pool 0
and Cloudflare lists the player as stored. For each workflow it reads every run there ever was, because a run that is started again
keeps its old place in the list. It refuses if a page is missing or malformed, or if the pages disagree with GitHub's count. Right
before it serves the reader, it reads all of it again and refuses if any run or workflow changed, or if staging was deployed since.
It puts the saved version back after a verdict, a refusal, a timeout, Ctrl-C or `SIGTERM`.

## When staging is not proven restored

- **The run was killed, or Cloudflare could not be reached.** Run
  `python3 scripts/music-player-exit.py restore --journal ~/music-player-exit.json`. It is safe to repeat. It refuses while the
  read, or a deploy that it started, is still running.
- **A deploy was cut off and can still land.** Staging serves the saved version, but Cloudflare never answered one of the script's
  deploys and the deployment history does not show it. Run `restore` again later. It succeeds once the deploy has landed and the
  saved version is back. If the deploy never appears, let Engineering decide, and delete the journal afterwards.
- **Staging serves a version that this run did not upload.** The script left it alone. Find out who deployed it and let
  Engineering decide what staging should serve. Keep the journal until then, and delete it afterwards.
- **Another version may have been overwritten.** The saved version serves, but someone else's deployment was replaced. Tell its
  owner before you delete the journal.

## Limits

- Cloudflare has no conditional deploy, so another deploy can still land between the last check and the script's own. That is why
  the workflows must be off. The script then finds the other version in the deployment history and reports it.
- `running` follows Cloudflare's documentation. It was checked with local workerd and Docker, not on Cloudflare.
- The verdict holds for the time of the read. Any later upload with a pool above 0 ends it.
- Serving the reader restarts staging's Music objects. `GuildMusic` is unchanged, so its own pending alarms still run. If one of
  them has to end an expired lease, the reader cannot confirm the stop. `GuildMusic` keeps the lease and tries again a minute later,
  until the saved version is back.
- Exit code 0 or 1 says that the version is restored, not that the player's alarm survived.
- Wrangler reaches the private entrypoint through a temporary preview session of its own on the same account.
