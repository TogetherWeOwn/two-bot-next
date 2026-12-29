# Next-window delta report for rollback decisions

`rollback-delta` reports how many rows Next inserted or updated after
`T_f` in each measurable bot-owned table. The report and `--export` are
read-only. `rollback-delta import` checks the file offline by default.
With `--apply --allow-live-target`, it inserts rows that do not conflict.
`rollback-delta compare` checks a restored database against the previous one,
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

## Before the bot starts on a restored database

A backup holds every row as it was then. If the bot starts on it, it can send a
message, publish a post or lift a ban for the second time. While you can read the
previous database, called the source here, it is the only one with the latest state
of every row. So use the source, or a copy of all of it.

1. Stop the bot, and let nobody write to the source.
2. If the bot can still run on the source, start it there again. Nothing is lost,
   and you need none of the following steps. Do this only while the bot has not
   started on the restored database. After that, each of the two has changes that the
   other one lacks.
3. If you can only read the source, copy all of it into a new, empty database. Make a
   native PostgreSQL copy after the bot has stopped, for example with `pg_dump` and
   `pg_restore`, or with a tool of your provider. Do not use `two-bot backup` for
   this. Its archives leave out some tables. If the new server lacks the
   [roles](database-roles.md) of the source, create them there first. Delete the dump
   file afterwards.
4. Follow [Restored databases](onboarding-operator-guide.md#restored-databases) for
   the copy. The last step there is this comparison. `TWO_PREVIOUS_DATABASE_URL`
   names the source, and `TWO_DATABASE_URL` the copy:

   ```sh
   rollback-delta compare > differences.txt
   ```

   Start the bot only after exit **0**, and change nothing in either database in
   between. After that start, use only the copy.

On any other exit, keep the bot off. **Do not repair the named rows by hand**, and do
not copy or delete single rows. Rows depend on each other, and no command fits every
table. Go back to step 2 or step 3.

A restored backup, with or without an import, has to pass the same comparison. After
the source has been in use, expect that it does not. An archive leaves out tables such
as `rollback_journal`, and an import adds rows but does nothing else.

If the source itself holds wrong data, correct it there while the bot is off. A backup
would also take back everything else that happened since. If you cannot read the source
any more, no comparison is possible. Keep the bot off, as
[Restored databases](onboarding-operator-guide.md#restored-databases) says.

## Importing an export

`rollback-delta import` adds the rows of an export to a restored database. It is for an
authorized cutover rollback only. It updates and deletes no row, and it moves no
sequence. So the bot still starts only after
[the comparison](#before-the-bot-starts-on-a-restored-database).

- Import before the bot starts on that database, and never after. The bot would give
  new rows the IDs of exported ones, and the import then skips those.
- First complete steps 3 to 5 of
  [Restored databases](onboarding-operator-guide.md#restored-databases). The import
  does not check opt-outs, deletion requests or erasures.
- Take one fresh export from the stopped source, after all privacy actions. Never
  import one from before a later opt-out or erasure. It can bring those rows back, and
  `repeat-privacy` does not find all of them afterwards. Do not repeat an opt-out or
  erasure after the import. It can delete new rows of a member who came back.
- Keep the export only for that window, under the retention rules of the source.

Check the file offline first. This writes nothing and needs no database:

```sh
rollback-delta import --file rollback-rows.ndjson
```

Both this check and `--apply` refuse a file over 8 MiB or a line over 1 MiB with exit
**2**. You can split a file between lines, with parent rows before their children. Never
cut a line. Then import it:

```sh
rollback-delta import --file rollback-rows.ndjson --apply --allow-live-target
```

Exit **3** means that rows with the same key differ. The import kept those of the
restored database and committed the rest. `--acknowledge-divergent` only changes the
exit code.

## What the comparison proves

`rollback-delta compare` reads `TWO_PREVIOUS_DATABASE_URL` (the source) and
`TWO_DATABASE_URL` (the restored database), each in one read-only snapshot. It writes
to neither.

- It takes the tables and sequences of the `public` schema from both databases.
  There is no list to maintain, so it also compares a table that no other part
  of this guide names.
- It compares every column of every row by SHA-256. A sequence may be ahead of
  the source, but not behind.
- stdout names rows by key only, or by all columns in a table without a key. IDs,
  numbers and dates are shown. Other values appear as the first 16 digits of their
  SHA-256. Member IDs are personal data, so delete `differences.txt` afterwards.
- One difference is required. The proofs that the empty import ends have to be gone,
  and `gateway_starts` has to be empty, because no gateway has run yet. Everything
  else has to be equal, also what a restore changes on purpose.
- Exit **0**: equal. Exit **3**: at least one difference. Exit **1**: a database could
  not be read, or both URLs name the same one. Exit **2**: wrong arguments or a
  missing URL.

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
| `gateway_starts` | `accept-with-reason` | Local gateway-start marker cleared on restore and import; holds no durable member state |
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

1. A draw can name a member whose entry is gone if it committed after erasure. Look
   for that in the source, before you copy or export it. Check both winner IDs and
   replaced winners against authorized requests. Run `erase-member` on the source for
   any remaining erased member.
2. Follow [Restored databases](onboarding-operator-guide.md#restored-databases).
   Run `repeat-privacy` and repeat authorized operator erasures **before**
   importing the delta. Import can bring back the receipts that replay uses
   to detect missing work.
3. The comparison at the end covers every round, its parent, entries, pending
   announcements and rerolls, also from before `--since`. If it names one, do not
   reconcile it by hand. Never redraw or reset announcement progress to fill a gap.
   Use [the source or a copy of it](#before-the-bot-starts-on-a-restored-database).
4. Record only counts and the decision. Keep the database offline if evidence is
   missing or an erased ID remains.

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
25006 read-only proof, the export row total, and the usage-error exits:

```sh
python3 scripts/cargo_cache.py run -- test -p two-bot-cutover --test rollback_delta_db
```
