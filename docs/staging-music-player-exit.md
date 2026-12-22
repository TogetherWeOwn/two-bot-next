# Read whether a stored staging player exited

`promote` refuses a release when Cloudflare has no record for a known staging player (see TWO Music in
[production-deploy.md](production-deploy.md)). This read answers two questions about that player without starting it:

- Is it one of staging's slots 1 to 3?
- Does the runtime say that its container is not running now?

**It has never run against Cloudflare.** Running it uploads to staging and needs four workflows switched off, so it needs
Engineering's approval first. `promote` does not accept its verdict. Accepting it would be a separate reviewed change to the
promotion rule.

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

[`music-player-exit.py`](../wrangler/scripts/music-player-exit.py) does the whole read. It prints the verdict or a refusal, and
never an ID. Do not run its steps by hand.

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
and Cloudflare lists the player as stored. Right before it serves the reader, it checks again that the workflows are off and that
nothing was deployed since. It puts the saved version back after a verdict, a refusal, a timeout, Ctrl-C or `SIGTERM`.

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
- The reader runs no player alarm. Cloudflare retries a failed alarm six times, which takes about two minutes, and then drops it.
  The real player arms a new one the next time anything wakes it, so after a longer read its cleanup is late. Exit code 0 or 1 says
  that the version is restored, not that such a cleanup has run.
- Wrangler reaches the private entrypoint through a temporary preview session of its own on the same account.
