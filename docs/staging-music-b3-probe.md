# Reset the B3 staging fixture room by hand

The [`music-staging-b3-probe`](../.github/workflows/music-staging-b3-probe.yml) workflow denies its listener View Channel,
Connect or Use Application Commands in the fixture room, one at a time. It puts the listener's own overwrite back after each
case, and its cleanup step does the same for a run that was cut off.

Follow these steps before the next run when one of these is true:

- The cleanup step failed, was cut off or never ran, for example because the runner was lost.
- A run stopped at its preflight with `the listener is already denied what the cases deny`.

Do not delete the listener's overwrite only because it is there. It may be the room's own setting, or hold someone else's change.

## Steps

1. Wait until nothing of the old run can write. Its cases stop by themselves within 20 minutes of the armed upload, even on a
   runner that GitHub has lost. A change already sent can take five minutes more to arrive.
2. Find what the overwrite was before the run. The log of the step that runs the cases has this line, with permission bits or
   `none`:

   ```text
   b3: the listener's own overwrite before the run: allow 2048, deny 0
   ```

   If the log is gone, open **Server Settings > Audit Log** in TWO Staging. Discord keeps entries for 45 days. The run's have the
   reason `TWO Staging B3 music permission probe`, and the oldest entry of that run shows the change from the original setting.
   If neither names it, stop and ask the owner of the fixture room.
3. Read what the overwrite is now. Run this from `wrangler/` with the IDs of the guild, both rooms and the listener. The token is
   the `MUSIC_STAGING_RESERVED01_TOKEN` identity's.

   ```sh
   GUILD= ROOM= OTHER= MEMBER=
   read -rsp 'Token: ' ADMIN_TOKEN; export ADMIN_TOKEN
   applied=$(printf 'header = "Authorization: Bot %s"\n' "$ADMIN_TOKEN" |
     curl --config - --silent --fail "https://discord.com/api/v10/channels/$ROOM" |
     jq -c --arg member "$MEMBER" '[.permission_overwrites[] | select(.type == 1 and .id == $member) | {allow, deny}][0]')
   echo "$applied"
   ```

4. Compare the two. The run adds one of the bits below to `deny` and takes the same bit out of `allow`. If they are equal, go to
   step 6. If anything else differs, someone else changed the overwrite: leave it and ask them.

   | Permission | Bit |
   | --- | --- |
   | View Channel | 1024 |
   | Connect | 1048576 |
   | Use Application Commands | 2147483648 |

5. Undo the run's change with the runner's own restore. It writes only while the room still holds exactly `applied`, and reads the
   room back. `original` is what you found in step 2, or `null` for `none`.

   ```sh
   original='{"allow":"2048","deny":"0"}'
   journal=$(mktemp -d)/journal.json
   jq -n --arg room "$ROOM" --arg member "$MEMBER" --argjson original "$original" --argjson applied "$applied" \
     '{$room, $member, $original, $applied}' > "$journal"
   B3_JOURNAL=$journal B3_FIXTURE=$(jq -nc --arg guild "$GUILD" --arg room "$ROOM" --arg other "$OTHER" --arg member "$MEMBER" \
     '{$guild, $room, $other, $member}') node staging/b3-run.mjs restore
   ```

   Go on only if it prints `{"case":"cleanup restore","restored":true}`.
6. If the cleanup step did not get as far as `music b3 probe run … disarmed`, dispatch `deploy-music-staging` with `joins` set to
   `0`, which only disarms staging.

The next run checks the overwrite again before it changes anything.
