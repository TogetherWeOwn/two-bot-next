# Next-window delta report for rollback decisions

`rollback-delta` reports how many rows Next inserted or updated after
`T_f` in each measurable bot-owned table. The report and `--export` are
read-only. `rollback-delta import` checks the file offline by default.
With `--apply --allow-live-target`, it inserts rows that do not conflict.
`rollback-delta compare` checks a restored database against the frozen source,
row by row. Only its result says that the bot may start.

See `crates/cutover/src/rollback_delta.rs`, `crates/cutover/src/rollback_import.rs`,
`crates/cutover/src/rollback_compare.rs`, and `crates/cutover/src/bin/rollback_delta.rs`.

## Invocation

```sh
# TWO_DATABASE_URL must be supplied through an authorized binding.
# On the controller, compilation/testing always uses the bounded-cache wrapper.
python3 scripts/cargo_cache.py run -- build -p two-bot-cutover --bin rollback-delta
# Run the built executable from the admitted slot identified by the wrapper:
<admitted-slot>/target/debug/rollback-delta \
  --since 2026-09-30T12:00:00Z \
  > <run-scratch>/rollback-delta.json
# With an NDJSON export of every post-T_f row (one {"table", "row"} per line):
<admitted-slot>/target/debug/rollback-delta \
  --since 2026-09-30T12:00:00Z --export <run-scratch>/rollback-rows.ndjson \
  > <run-scratch>/rollback-delta.json
```

Reports and exports require `TWO_DATABASE_URL` and an RFC3339 timestamp
for `--since`. A missing, malformed, or future timestamp causes exit **2**
before the tool connects. Other invalid arguments and exports over the row
limit also cause exit **2**. Exit **0** means success. A failed connection
gives exit **1**. The tool runs no migrations and hides database errors and URLs.

## Importing an export after a restore

For a plain restore, follow
[Restored databases](onboarding-operator-guide.md#restored-databases).
Do not copy or export the previous database. Step 2 permits a bounded
export only for an authorized cutover rollback. Keep it only for that
window under the source database's retention rules.

Exports preserve row IDs. On a fresh target, `events.id` resumes at its
backup position if the archive records it. With v21 and v22 archives,
`rollback_journal.id` starts at 1. If the bot reuses an ID, the importer
skips the exported row. Step 4 prevents that.

A test runs every command of these steps on a restored database.

1. While the bot still runs on the source database, let it finish the deletions
   that members wait for. With `TWO_RETENTION_MODE=execute` it does this every
   15 minutes. Then this returns no row:

   ```sql
   SELECT request_id FROM public.retention_deletion_requests WHERE status = 'pending';
   ```

   If the bot cannot run, or a request stays open, leave it open. The bot
   finishes it after its next start. Do not use `erase-member` for it. That
   command also deletes the record of the request and of earlier ones.

   Then stop the bot, and let nobody write to the source from here on. If you
   cannot read the source any more, keep the bot off.
2. If the frozen source is reachable and you need an export, take one
   fresh export after all privacy actions. `TWO_DATABASE_URL` still names
   the source, and `$since` is `T_f`. Use this file in place of older
   exports.

   ```sh
   rollback-delta --since "$since" --export rollback-rows.ndjson > rollback-delta.json
   ```

   After a successful export, run this offline check from the export
   directory before restoring the backup.

   ```sh
   rollback-delta import --file rollback-rows.ndjson
   ```

   Even below the export limit of 50,000 rows per table, both the dry run
   and `--apply` refuse files over 8 MiB or lines over 1 MiB with exit **2**.
   If a line is too large, stop and keep the bot off. Never truncate a row.

   If only the file is too large, split the same fresh export into files
   of at most 8 MiB. Keep each complete NDJSON line exactly once. The
   importer orders rows and commits separately for each file. Put parents
   in the same file as their children or in an earlier file. Check each
   file offline. If you cannot preserve that order or any check still
   fails, stop and keep the bot off.

3. Restore the backup into a separate database. Keep the bot off. For a
   logical restore, set `TWO_RESTORE_URL` to a fresh, migrated database. Use
   your archive path. An empty database without the schema fails with exit **1**.

   ```sh
   two-bot restore backup.ndjson.gz --force
   ```

   Then set `TWO_DATABASE_URL` to the restored database and
   `TWO_PREVIOUS_DATABASE_URL` to the source, for all steps that follow.
4. After either a logical or a native PostgreSQL restore, advance every
   sequence to its position in the source. Otherwise the bot could give an ID
   a second time. An opt-out can remove an event while its ID remains in
   `rollback_journal`, so the rows alone do not show which IDs were used.
   A higher position stays. Gaps do no harm.

   ```sh
   psql "$TWO_PREVIOUS_DATABASE_URL" -XqAtw -v ON_ERROR_STOP=1 -o sequences.sql -c "
     SELECT format('SELECT setval(%L, %s(%s, last_value)) FROM public.%I;',
                   format('public.%I', sequencename),
                   CASE WHEN increment_by > 0 THEN 'GREATEST' ELSE 'LEAST' END,
                   last_value, sequencename)
     FROM pg_sequences WHERE schemaname = 'public' AND last_value IS NOT NULL"
   psql "$TWO_DATABASE_URL" -Xqw1 -v ON_ERROR_STOP=1 -o /dev/null -f sequences.sql
   rm sequences.sql
   ```

5. For a native restore with no export to import, run the empty import in step 2 of
   [Restored databases](onboarding-operator-guide.md#restored-databases).
   This ends stay proofs and clears `gateway_sessions.verified_checkpoint`.
   For every restore, complete that guide's privacy steps 3 to 5 before
   importing any export.

   `rollback-delta import` does not check opt-outs, deletion requests, or
   erasure fences. An older export can bring back rows removed by a later
   opt-out or erasure. Even a fresh export can restore post-backup rows
   for a pending deletion. They remain until the bot's retention job
   fulfills the request after startup or an operator completes that
   pending erasure. `two-bot erase-member` defaults to a dry run.
   Never repeat an opt-out or erasure after import. A second erasure
   can delete new rows for a member who came back.

   Never import an export taken before a later opt-out or erasure. If the
   source is reachable, use only the fresh export from step 2 and discard
   older ones. If only older exports exist, import one only after removing
   the rows of every member who opted out or was erased after it was
   taken. If you cannot tell who that is, do not import it and keep the
   bot off.
6. Confirm that every required file passes the offline check in step 2
   before applying any of them. Import the files in parent-first order
   before starting the bot. Run this for each file with its own path.

   ```sh
   rollback-delta import --file rollback-rows.ndjson --apply --allow-live-target
   ```

   On exit **3**, the importer has already committed the nonconflicting
   rows. Inspect every `divergent <table>:<key>` line and each table's
   count. Only the first 50 keys appear. Compare the export with the
   target for the rest.

   - Stop if any `rollback_journal` or `events` row diverges. Stop on a
     serial ID collision in any table. Keep the bot off.
   - After step 5, expect conflicts in `steam_member_erasure_fences` and
     `music_member_erasure_fences`. Step 8 settles them.
   - Expect `rollback_watermarks` conflicts with multiple files after a
     logical restore, or on the first file after a native PostgreSQL restore.
     A skipped row leaves the target's `last_journal_id` unchanged.
   - Any mutable row updated after `--since` can diverge.
     `ON CONFLICT DO NOTHING` keeps the backup row and drops the update.
     Examples include `members`, `member_levels`, `guild_settings`,
     `gateway_sessions`, `tickets`, `giveaways`, and `scheduled_events`.

   On a rerun, `--acknowledge-divergent` changes exit **3** to **0**. It
   still skips conflicting rows.
7. Run `two-bot repeat-privacy` again as a dry run. Confirm **0 opt-outs**
   and **0 requested deletions**. This check alone does not prove that an
   older export brought nobody back. Step 8 does.
8. Compare the restored database with the frozen source. Do this after every
   restore, also without an export and also if every import ended with exit
   **0**. The export and the import can both miss a deleted row, or a change
   that left the row's time alone. The bot could then send a message or lift
   a ban for the second time.

   ```sh
   rollback-delta compare > differences.txt
   ```

   Each line names one row or sequence. Settle every line, with the bot off, and
   never change the source. Take the table and the key from the line:

   ```sh
   table=sticky_messages
   key="guild_id = '1' AND channel_id = '10'"
   ```

   `COLUMN is null` in the line is already a condition. For a value that starts
   with `sha256:`, the condition is
   `encode(sha256(convert_to(COLUMN::text, 'UTF8')), 'hex') LIKE 'DIGITS%'`.

   - `extra` row: delete it from the restored database.

     ```sh
     psql "$TWO_DATABASE_URL" -Xqw -v ON_ERROR_STOP=1 \
       -c "DELETE FROM public.$table WHERE $key"
     ```

   - `missing` row: copy it from the source. Do not delete anything first.

     ```sh
     psql "$TWO_PREVIOUS_DATABASE_URL" -Xqw -v ON_ERROR_STOP=1 \
       -c "\copy (SELECT * FROM public.$table WHERE $key) TO 'row.tsv'"
     psql "$TWO_DATABASE_URL" -Xqw1 -v ON_ERROR_STOP=1 \
       -c "\copy public.$table FROM 'row.tsv'"
     rm row.tsv
     ```

   - `different` row: delete it, then copy it.
   - `behind sequence`: run step 4 again.
   - `other settings of sequence`, a missing or extra table, or other columns: the
     two databases have different migrations. Restore again into a database of the
     same version.

   A key may cover several rows if all of them are named. If PostgreSQL refuses a
   command:

   - A row is still referenced from another table: first delete the rows there that
     refer to it, also if they are not named. The error gives the table and the
     value. Deleting a row can also delete rows that belong to it. The next
     comparison names all of these as `missing`, so copy them then.
   - A row refers to one that is not there yet: copy that one first.
   - `guild_settings_audit` is append-only: only a missing row can be settled.
     With an extra or different one, restore again.

   These tables need more than that:

   - `privacy_opt_out_audit`, `steam_member_erasure_fences` and
     `music_member_erasure_fences`: step 5 wrote later times here. They have to
     be those of the source again, because the bot refuses what a member did before
     such a time. All rows have to equal the source, so here `key=TRUE` may delete
     and copy the whole table.
   - `member_erasure_audit`: an extra receipt that does not start with `restore:` is
     from an erasure without that prefix. Repeat that erasure as in step 5, then
     delete the named receipt.
   - `moderation_scheduled_unbans`: the command accepts open unbans that the
     restore quarantined.
   - `steam_member_games`, `steam_member_links`, `music_play_history` and
     `voice_heat_hours`: settle the named rows, or delete all rows of that table
     as a logical restore does.
   - `gateway_starts`: a gateway already ran on the restored database. Restore
     again.
   - Rows of a member whose deletion is still open in the source: copy them back.
     The bot deletes them after its start.

   `guild_settings` gets a new token on every write, and an old token must not fit
   again. Settle its values first. If its rows or `guild_settings_revision` are
   still named, run this on the restored database. `REVISION` is `revision` in
   `guild_settings_revision` of the source.

   ```sql
   UPDATE public.guild_settings SET guild_id = guild_id;
   UPDATE public.guild_settings_revision SET revision = REVISION;
   ```

   If you changed `members`, `gateway_sessions` or `gateway_onboarding_jobs`,
   end the copied proofs with an empty import:

   ```sh
   : > empty.ndjson
   rollback-delta import --file empty.ndjson --apply --allow-live-target
   ```

   Then run `rollback-delta compare` again. Go on only with exit **0**, and
   change nothing in either database after that. If you cannot settle a line,
   keep the bot off.
9. Start the bot on the current version. After that, never import an
   export into this database.
10. If you are rolling back to an older version, do it only now. Follow
    [Rollback](onboarding-operator-guide.md#rollback). Let the current
    version catch up on the onboarding queue, verify that no rows remain
    open, then switch versions.

## What the comparison proves

`rollback-delta compare` reads `TWO_PREVIOUS_DATABASE_URL` (the frozen source)
and `TWO_DATABASE_URL` (the restored database), each in one read-only snapshot.
It writes to neither.

- It takes the tables and sequences of the `public` schema from both databases.
  There is no list to maintain, so it also compares a table that no other part
  of this guide names.
- It compares every column of every row by SHA-256. A sequence may be ahead of
  the source, but not behind.
- stdout names rows by key only, or by all columns in a table without a key. IDs,
  numbers and dates are shown. Other values appear as the first 16 digits of their
  SHA-256. Step 8 shows how to find such a row. Member IDs are personal data, so
  delete `differences.txt` afterwards.
- What may differ is listed in `RULES` in the code, with the reason. Each rule stands
  for something that the restore or these steps do, and accepts no more than that:
  - Stay proofs have to be gone.
  - Open unbans may be quarantined.
  - Erasure receipts may be extra, if they say that the recovery wrote them and are
    newer than every receipt of the source.
  - Tables that a restore clears may be empty.
  - Settings may have newer tokens.

  stderr counts what was accepted. A missing rule stops the start. It cannot hide a row.
- Exit **0**: no difference without a reason. Exit **3**: at least one. Exit **1**:
  a database could not be read, or both URLs name the same one. Exit **2**: wrong
  arguments or a missing URL.

It cannot know what happened in Discord after the source stopped, or whether
someone still writes to the source. Step 1 covers that.

## What the report proves

Each table reports `{table, status, columns?, count?, reason?, disposition?}`.
`status` is `measured` (exact post-`T_f` row count), `unmeasurable` (no usable
timestamp column, with a reason plus a rollback `disposition`, see
[Dispositions for unmeasurable tables](#dispositions-for-unmeasurable-tables)),
or `missing` (table absent from this database, e.g. a partially migrated one).
`measured` and `missing` entries carry no `disposition` key. Every classified
table appears exactly once: the unit test fails on any unclassified
`sql/database_role_matrix.sql` / backup-allowlist table, and on any spec
entry that appears in neither list.

- All reads run inside one `REPEATABLE READ, READ ONLY` transaction (see
  `legacy_verify::read_only_transaction`), so the per-table counts share a
  single snapshot. The transaction explicitly rolls back; errors also roll
  back. A write inside the snapshot fails with SQLSTATE 25006.
- Recency uses each table's timestamp column(s): a plain comparison for one
  column, `GREATEST` over null-tolerant casts for several (so projection
  tables such as `members` catch updates to any column). Every predicate
  casts to `timestamptz`: a no-op on real timestamps, and a parse of the
  canonical ISO-8601 UTC text in the legacy-shaped TEXT columns (e.g.
  `tickets.created_at`).
- The NDJSON export refuses rather than truncates when any table exceeds
  50,000 post-`T_f` rows, so a mis-set `--since` cannot silently spill a
  partial window into a rollback decision.

## Dispositions for unmeasurable tables

Every `unmeasurable` report entry carries a rollback `disposition`
alongside its `reason` (and no `count` or `columns`):

- `accept-with-reason`: the rollback decision accepts the stated reason as
  the window handling, with the named alternate measured evidence attached
  to the window record (required where the disposition map or the
  voice-window section below names it). Used only where the spec reason or
  the reviewed voice-window disposition below names alternate measured
  evidence (including a per-table dump comparison), an accepted reason,
  seed reference data, or no durable state.
- `manual-reconcile-required`: the window delta for this table is invisible
  to the report and no alternate measured evidence is named. The rollback
  operator reconciles it by hand before GO (per-table dump comparison,
  moderator record, or config export pair recorded in the window log). The
  watermark-gap trigger fires on any such entry until the manual
  reconciliation is attached. Never silently accept loss for these tables.

Pinned map (mirrored in `crates/cutover/src/rollback_delta.rs`
`TABLE_SPECS`; the coverage test fails on any unmeasurable table missing
from this map, and the acceptance battery pins the JSON encoding):

| Table | Disposition | Why |
|---|---|---|
| `backfill_history_messages` | `manual-reconcile-required` | Catch-up inserts are invisible after the fact; no alternate measured evidence is named for the window |
| `community_scorecard_attempts` | `accept-with-reason` | A completed week is visible via `community_scorecard_runs.generated_at` |
| `gateway_onboarding_jobs` | `accept-with-reason` | Transient restart-recovery queue; rows hold no durable member state |
| `giveaway_draws` | `manual-reconcile-required` | Erasure edits winners and rerolls without changing `drawn_at`. [Reconcile all rounds](#reconcile-giveaway-draws-before-starting-the-gateway). |
| `guild_settings_revision` | `accept-with-reason` | Changes are visible via `guild_settings.updated_at` |
| `level_role_rewards` | `manual-reconcile-required` | Wholesale-replaced configuration with no alternate evidence named |
| `lfg_roles` | `accept-with-reason` | Child rows are created and updated with the parent `lfg_posts` row |
| `moderation_channel_executions` | `accept-with-reason` | Written with its parent `moderation_idempotency` claim (measured via `claimed_at`) |
| `rank_ladder` | `accept-with-reason` | Rows rewritten with each rank snapshot (measured via `rank_snapshots.snapshot_at` in the same transaction) |
| `retention_purge_checks` | `manual-reconcile-required` | A row with `asked` or `yes`, or with a `due_at` that has passed and no queued purge, calls for a retention alert that no other table holds yet. So does a row of `retention_guild_purge_queue` that starts with `returned:late:`. Have the responsible person review those purges before the source database goes away |
| `self_role_exchange_baselines` | `accept-with-reason` | Pinned/retired in place by the legacy-journal path; accepted with a per-event baseline dump comparison (freeze vs rollback) as alternate evidence |
| `steam_member_games`, `steam_member_links` | `accept-with-reason` | Restore clears these snapshots. The opted-in web contract can rebuild them. |
| `music_favorites`, `music_member_settings` | `manual-reconcile-required` | These tables carry no write time. Keep music disabled during recovery and reconcile with current erasures before reopening it. Logical restore clears these tables and keeps the newest cutoffs. |
| `music_play_history` | `accept-with-reason` | Logical restore drops recent plays so member erasures and DJ clears survive recovery. |
| `music_playlists`, `music_playlist_items` | `manual-reconcile-required` | Logical restore clears private playlists and tracks. Reconcile with current erasures before re-enabling music. |
| `voice_channel_templates`, `voice_game_aliases`, `voice_random_lists`, `voice_random_list_choices`, `voice_logging`, `voice_logging_mention_members`, `voice_logging_mention_roles`, `voice_guild_settings`, `voice_command_roles`, `voice_command_role_members` | `accept-with-reason` | Wholesale-replaced configuration, accepted with the freeze/rollback configuration export pair below as alternate evidence |
| `voice_creators` | `accept-with-reason` | Accepted with the export pair plus a per-guild full-row dump comparison as alternate evidence (see below) |
| `voice_heat_hours` | `accept-with-reason` | Catalog-only check: absent is `missing`; if present, timestamps describe observations, not writes. Backups omit this derived data and restores clear it. |
| `voice_logging_settings`, `voice_access_controls` | `accept-with-reason` | Mutable per-guild settings rows; accepted with the read-back pair below as alternate evidence |
| `web_contract_meta` | `manual-reconcile-required` | Singleton contract row; a window change is invisible and no alternate measured evidence is named |

A new `unmeasurable` spec without a pinned disposition breaks the coverage
test (`acceptance_every_unmeasurable_spec_has_a_pinned_disposition`): pin
`accept-with-reason` only under the rule above, otherwise
`manual-reconcile-required`.

## Reconcile giveaway draws before starting the gateway

Keep both databases offline to users and stop all writers. Keep the previous
database available. A draw can change long after its original announcement.
The export omits **all** draws, including new rounds. Import rejects older
files that contain draws. Regenerate the export with the current tool.

1. Follow [Restored databases](onboarding-operator-guide.md#restored-databases).
   Run `repeat-privacy` and repeat authorized operator erasures **before**
   importing the delta. Import can bring back the receipts that replay uses
   to detect missing work.
2. After import, compare every round by guild, giveaway and draw number with
   the frozen source. Include rounds before `--since`. Check the parent,
   entries, pending announcements and rerolls. Account for removed giveaways
   and missing rounds. Never redraw or reset announcement progress to fill a gap.
3. Reconcile only verified, privacy-cleared state. Preserve `drawn_at`, winner
   order, zero-filled slots and `single:0`. A draw can name a member whose
   entry is gone if it committed after erasure. Check both winner IDs and
   replaced winners against authorized requests, even when replay reports zero.
   Repeat `erase-member` on the target for any remaining erased member.
4. Verify the result before reopening access. Record only counts and the
   decision. Keep the database offline if evidence is missing, a round cannot
   be reconciled or an erased ID remains.

## Reviewed disposition: unmeasurable voice tables (voice window)

`rollback-delta` marks a table `unmeasurable` when it has no usable
timestamp column (`crates/cutover/src/rollback_delta.rs`, `TABLE_SPECS`).
Thirteen of those specs are voice-prefixed. The rollback trigger document
fires its watermark-gap trigger on any `unmeasurable` table without a
reviewed disposition; this section is that disposition for the voice
window, recorded 2026-10-04 from an offline tabletop replay of the trigger
document against merged source (verdict on the day: no data, no reviewed
disposition on record). Every unmeasurable table now carries its `disposition`
in the report JSON per the map above; this section records the reviewed
alternate evidence for the voice window.

| Tables | Why unmeasurable | Disposition | Alternate evidence for the window |
|---|---|---|---|
| `voice_channel_templates`, `voice_game_aliases`, `voice_random_lists`, `voice_random_list_choices`, `voice_logging`, `voice_logging_mention_members`, `voice_logging_mention_roles`, `voice_guild_settings`, `voice_command_roles`, `voice_command_role_members` | No timestamp column; replaced wholesale by `PgVoiceConfigStore::apply` (migration `0229_voice_config.sql`) | Accept the reason. `apply` rewrites every section for a guild in one advisory-locked transaction (`crates/cutover/src/voice_config_store.rs`), so a window write is all-or-nothing per guild and per-row timestamps would add no signal | Freeze-time vs rollback-time configuration export pair: `snapshot` the guild (`PgVoiceConfigStore::snapshot`, the same read the `/export` command serves in `crates/bot/src/voice_rooms.rs`) and serialize with `export_configuration` (`crates/core/src/voice_config.rs`; it refuses with `ExportTooLarge` only for a guild whose compact file is over the 256 KiB import cap; for such a guild, diff the two `snapshot` values directly). Diff the two exports: any difference is the window's config delta, an empty diff proves no config write |
| `voice_creators` | No timestamp column; upserted in place (`PgRoomStore::add_creator`, `write_creators` in `apply`) | Accept with the evidence alongside. The creators section rides the same export pair, except the V9b text-channel name and viewer-role columns, which the configuration does not carry (see the codec-gap note in `voice_config_store.rs`) | (1) The export pair above for all carried columns. (2) Per-guild `voice_creators` full-row dump comparison (freeze vs rollback) plus a row-count check, covering the non-carried columns |
| `voice_logging_settings`, `voice_access_controls` | Mutable per-guild settings rows with no timestamp column (migrations `0228_voice_logging_settings.sql`, `0227_voice_access_controls.sql`); defaults apply when absent | Accept the reason. Each table holds at most one row per guild, replaced atomically by a single upsert (`save_logging_settings`, `save_access_controls` in `crates/cutover/src/voice_rooms.rs`) | Read-back pair at freeze vs rollback through the store readers (`logging_settings`, `access_controls`) or a single-row `SELECT`; any difference is the window's settings delta |

### Replay rule for the voice window

When a `rollback-delta --since T_f` report's only `unmeasurable` entries
are the thirteen tables above, the watermark-gap trigger does not fire for
lack of disposition: each table is covered either by an accepted reason or
by the named alternate evidence, which the rollback operator attaches to
the window record. The trigger still fires on an export-cap refusal (any
table over the 50,000-row cap) or an incomplete journal capture, exactly
as the trigger document states. The measured voice tables (`voice_rooms`
via `created_at`/`owner_touched_at`/`name_touched_at`/`privacy_touched_at`,
`voice_create_reservations` via `created_at`/`settled_at`,
`voice_room_blocks` via `created_at`, `voice_join_grants` via `created_at`,
the owner-grant journal (`voice_owner_grants`) via `touched_at`,
`voice_text_companions` via
`created_at`, the append-only `voice_vote_kick_audit` via `occurred_at`, and
the event voice pair (`event_voice_channels` via
`created_at`/`updated_at`, `event_voice_presence` via
`joined_at`/`left_at`, and the event instance windows
(`event_instance_windows`) via `observed_at`/`omitted_at`/`revoked_at`) need no
disposition: their counts are the evidence. The journal is not append-only
deletion history: completion deletes non-current recipients and marks the
retained row completed (`pending = FALSE`, `touched_at` refreshed), so the
report counts surviving rows touched after the baseline, not every grant ever
prepared. A reservation accepted before the baseline
but bound or rolled back after it is included in both count and export. A block removed
after the freeze deletes its row, so `voice_room_blocks` measures additions only; a grant
revoked or refused after the freeze deletes its row, so `voice_join_grants` measures
approvals only.

Read access does **not** authorize execution against real databases for
tests. Acceptance uses only the disposable test service below. Operational
rollback execution requires its own authorized endpoint/credential context.

## Acceptance

Unit coverage (no database): `--since` validation, matrix/allowlist
classification, predicate shape. Real-SQL acceptance:
`crates/cutover/tests/rollback_delta_db.rs` seeds rows before and after `T_f`
across `events`, `members`, `member_levels`, `tickets`, and
`guild_settings`, asserts exact counts, unmeasurable/missing reporting, the
25006 read-only proof, the export row total, and the usage-error exits.
It also runs `compare` on rows that a restore took back without a new time.
`crates/cutover/tests/privacy_restored.rs` runs every command of the import steps on
a restored database until `compare` finds nothing, and settles a row of every table.
It needs the bot's own binary, so build that first:

```sh
python3 scripts/cargo_cache.py run -- build -p two-bot --bin two-bot
python3 scripts/cargo_cache.py run -- test -p two-bot-cutover --test rollback_delta_db --test it -- privacy_restored rollback guide compare
```
