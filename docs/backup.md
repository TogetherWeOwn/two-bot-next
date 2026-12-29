# Backups, restore drills, and sealed guild-config snapshots (TOG-9881)

Rust port of the legacy `two-bot` cutover-data surface (frozen source
`two-bot` `main @ d5d11793`): v15 dump format with v3/v4/v5/v6/v7/v8/v9/v10/v11/v12/v13/v14 read compatibility,
SigV4 off-box upload, retention
math, sealed guild-config snapshot + restore planner, and the three timer
equivalents. Code: `crates/core/src/backup/`, CLI: `two-bot backup |
restore | backup-upload | guild-config-snapshot | guild-config-restore`
(`crates/bot/src/backup_cli.rs`). Units: `deploy/two-bot-next-*`.

**Never production services or tokens.** Dumps, restores and drills run
against scratch Postgres only (tests: agent-testdb `two_next_backup_test` /
`two_next_restore_drill`). The restore target is a different variable
(`TWO_RESTORE_URL`, never `TWO_DATABASE_URL`) and real restores additionally
require `--force`. This confirmation is not authorization to target production.
`restore` enforces the rule by value: a target that normalizes to the live
database (scheme alias, host case, ports defaulted from `PGPORT` exactly as
the driver seeds them, and credential/query spellings folded away;
`?host=`/`?hostaddr=`/`?dbname=`/`?port=` overrides honored; database
derived exactly as the driver derives it, so `//prod` names `prod`;
socket spellings — encoded authority, `?host=`, redundant separators, `.`
segments, trailing slash — folded component-wise),
or whose database name is a production marker (`prod`, `production`,
`two_prod`, `two_production`, `live`, `two_live`), is refused with a fixed
message on stderr and exit 2 — even with `--force`, and without echoing
either URL. A target whose effective target cannot be proven — omitted
database, an empty `?host=`/`?hostaddr=`/`?dbname=` override, or a socket
directory mixed with a plain host (the driver's socket slot is sticky) —
is refused the same way: name the scratch database explicitly.
`--dry-run` still previews without that comparison.

## Readback and compatible rollback for 0475

Use this rehearsal when the proposed production change applies cutover
migration 0475 to existing event windows. Check exact membership in the
candidate's [read-only migration plan](runbook.md#production-migrations-and-redeploy).
Reconcile both ledgers on the temporary copy against the pinned candidate
and pre-change plan. Require a successful 0472 with its source checksum,
0475 absent before apply and successful with its source checksum afterward,
and only the reviewed changes to either ledger. A higher version can already
be present. Use the existing [rollback checks](migrations.md#rollback-compatibility)
for the full forward and previous app pair.

Use a fresh clone-only Bot runtime login and a separately pinned direct
endpoint, restored branch ID, SQL database and effective SQL login. Confirm
the PlanetScale routing username ends in the restored branch ID and require
`verify-full` on port 5432. The SQL checks the database and session role;
branch identity comes from the connection binding. In a clean environment,
configure a private libpq service named `restore_bot` with that connection
and a bounded connect timeout. Supply its password out of band.

```sh
read_0475() {
  psql -XqAtw --dbname='service=restore_bot' \
    --set="expected_database=${RESTORE_DATABASE:?}" \
    --set="expected_role=${RESTORE_BOT_LOGIN:?}" \
    --set="phase=$1" --set="expected_legacy=${2-}" --set="expected_fence=${3-}" \
    --file=sql/attendance_0475_readback.sql 2>/dev/null
}
```

A successful line contains `ok` or `empty`, the window count, legacy-field
SHA-256, non-null fence count and fence SHA-256. `empty` records zero windows
and zero row-level fence coverage. Any nonzero exit invalidates the readback.
The probe refuses tables above 100,000 rows. Keep evidence to the counts,
digests and fixed status. Compare `before` on the restored copy with the
independently selected pre-change `capture` summary for the recovery point,
passing its legacy SHA-256 as the second argument. Compare row counts to the
baseline throughout the rehearsal.

Apply the exact candidate on the isolated copy. After verifying the 0475 ledger
entry, run this query in a read-only transaction with the copy's migration-plan
reader and keep its single digest.

```sql
SELECT pg_catalog.encode(pg_catalog.sha256(pg_catalog.timestamptz_send(installed_on)), 'hex')
FROM public._sqlx_migrations WHERE version = 475 AND success;
```

Before any app writes, call `read_0475 after` with the legacy SHA-256 as the
second argument and the ledger timestamp digest as the third. It requires
every preexisting row to have the exact migration-time fence.

Rehearse app rollback with the pinned previous compatible build's affected
read under its runtime login and with external egress disabled. Keep the
column, ledger entry and fence values. Repeat `after` and require the entire
summary to match the first `after` result. The disposable CI fixture exercises
the previous event-voice window SELECT, whose explicit projection ignores
the new column. Qualify the exact previous artifact independently.

If Web consumes these windows or a projection derived from them in the pinned
release, run the affected query under Web's own clone-only role and compare its
expected result before, after and after rollback. The current upcoming-events
view reads `scheduled_events`, and the Bot result covers only the Bot path.
Keep staging pins independent. The production release owns exact qualification,
the fresh provider backup and temporary restore when required, no-egress and
private handling, verified same-day copy deletion and credential removal, and
independent release approval. This invocation reads only the affected table.

### Synthetic release restore handoff

The [offline fixture](../scripts/ci/fixtures/release_restore_handoff.json)
shows evidence for the release bundle that applies 0475, Cutover 0479–0482
and Store 0478. It pairs before, forward and post-undo Bot runtime and Web
reader results with the same restored copy. The reads include the legacy
windows and upcoming events, plus empty attendance and voice heat on the
expanded schema. The selected [schema inverse](../sql/release_schema_inverse.sql)
retains 0475 and its fence, removes only the expansion entries from both
ledgers and returns the Web contract to 1.0. The example compares digests of
the unchanged rows in each ledger against the baseline. It records when
each app read was taken and keeps only aggregate query results.

Record the provider readback showing the exact copy is absent on the UTC
day it was restored. Record a separate absence check for all temporary
credential entries after removal. An accepted delete or a check of a
different copy or entry leaves cleanup unverified. The fixture and its
[acceptance test](../scripts/ci/test_release_restore_handoff.py) run offline
in the existing CI suite. The release thread supplies actual observations
and owns the restore, undo rehearsal and cleanup.

## Stable failure codes

Every `backup`, `restore`, `backup-upload`, `guild-config-snapshot` and
`guild-config-restore` failure line
ends with a stable `code=<snake>` token so agents can match failure classes
without substring-matching English. The human-readable text is unchanged;
the code is additive. Success lines (`backup: done`, `RESTORE VERIFIED`,
`DRY RUN VERIFIED`, `guild-config-snapshot: stored`,
`backup-upload-s3: stored`, `snapshot and drift report uploaded`) carry no
code and are byte-identical.

`two-bot backup`:

- `backup_usage` — unexpected extra argument (usage refusal, exit 2).
- `backup_missing_database_url` — `TWO_DATABASE_URL` unset or not Postgres.
- `backup_retention_refused` — `TWO_BACKUP_KEEP` would prune every backup.
- `backup_dest_create_failed` — cannot create the destination directory.
- `backup_pool_open_failed` — cannot open the database pool (redacted).
- `backup_stat_failed` — dump written but cannot be statted.
- `backup_empty_event_log` — zero `events` rows; refusing a hollow backup.
- `backup_dump_failed` — the dump itself failed.
- `backup_prune_failed` — retention pruning failed.

`two-bot backup-upload <dump>`:

- `backup_upload_usage` — expected exactly one argument.
- `backup_upload_not_regular_file` — the path is not a regular file.
- `backup_upload_empty_file` — refusing to upload an empty file.
- `backup_upload_dump_too_large` — the dump exceeds the 1 GiB cap.
- `backup_upload_s3_target` — S3 target/env misconfigured.
- `backup_upload_read_failed` — cannot read the dump file.
- `backup_upload_put_status` — PUT returned a non-2xx status.
- `backup_upload_put_failed` — the PUT request failed.

`two-bot restore <dump> --force`:

- `restore_live_target_refused` — `TWO_RESTORE_URL` normalizes to the live
  database, names a production database, or cannot be proven different
  (omitted database, empty overrides, socket/host mixes); fixed refusal,
  exit 2, even with `--force`. `--dry-run` still previews.

`two-bot guild-config-snapshot`:

- `snapshot_usage` — unexpected extra argument (usage refusal, exit 2).
- `snapshot_token_load_failed` — cannot load the staging token.
- `snapshot_token_check_refused` — the token failed the staging check.
- `snapshot_guild_id_failed` — `DISCORD_STAGING_GUILD_ID` missing/wrong.
- `snapshot_governed_api_failed` — cannot build the governed API client.
- `snapshot_identity_failed` — API identity assertion failed.
- `snapshot_capture_failed` — guild capture failed.
- `snapshot_atomic_write_failed` — atomic snapshot/drift write failed.
- `snapshot_reread_failed` — cannot re-read the written snapshot.
- `snapshot_hash_changed` — snapshot hash changed after the write.
- `snapshot_seal_missing` — written snapshot lacks its integrity seal.
- `snapshot_local_only_refused` — no upload command; local-only refused.

`two-bot guild-config-restore --apply`:

- `guild_restore_apply_failed` — a mid-apply failure; the report names
  landed vs pending operations (labels only). Exit 1. Completion prints
  `DID <op>` per operation only as each operation lands.

Bounded upload helper (`backup` and `guild-config-snapshot`: external
upload command; argv and child output never echoed):

- `upload_exit_nonzero` — helper exited nonzero.
- `upload_spawn_failed` — helper failed to start.
- `upload_wait_failed` — waiting on the helper failed.
- `upload_timed_out` — helper exceeded its 30-minute budget; terminated.

## The format

Gzipped NDJSON, one object per line: `manifest` / `row` / `end`. New dumps
write **v23** (including guild event templates and reminder rules, Steam and music erasure cutoffs, durable voice-create reservations, the retention
queues, the seasonal XP projection, the event store: voice capture plus
presence capture plus member-capture deltas plus message/reaction capture
plus thread lifecycle plus stage/interaction-observe/audit-log capture plus
invite/scheduled-event capture, the stream go-live ledger, guild game-activity
aggregates, the assistant monthly-cap ledger, the scheduled-event
epoch-claim guard, the scheduled-event delete tombstones and the admin API
token registry, event voice pair, three starboard tables, three giveaway tables, the event instance windows and the attendance tables); the reader also accepts
frozen **v3**, pre-reservation **v4**, pre-v6-tables **v5**, pre-seasonal **v6**,
pre-stream-ledger **v7**, pre-guild-counters **v8**, pre-epoch-claim **v9**,
pre-tombstone **v10**, pre-registry **v11**, pre-event-voice **v12** and
pre-starboard **v13**, pre-giveaways **v14**, pre-instance-windows **v15** and
pre-attendance **v16**, pre-Voice Seeding **v17**, pre-Steam-cutoff **v18** and
pre-music-cutoff **v19**, pre-event-tools **v20**, pre-music-positions **v21**
and **v22** without the journal position. Databases with only the cutover
migrations lack `rollback_journal` and still produce v22 archives.

**0480 rollback:** A pre-0480 binary refuses v17 archives and cannot run member
erasure or drain guild purges on the migrated schema, even with empty attendance
tables. Binary rollback leaves the schema in place; a v16 archive alone is not
a fallback. Before applying 0480, qualify a compatible recovery build and
archive on a migrated test database (restore, erasure and guild purge). Use
that build for forward recovery if no compatible rollback image exists.

**0511 rollback:** A pre-0511 binary cannot dump, run member erasure or drain
guild purges, because 0511 renames `member_leaderboard_opt_outs` to
`leaderboard_hides`. The break is deliberate: see
[Roll back past migration 0511](runbook.md#roll-back-past-migration-0511).
Archives made before 0511 still restore, with each row as a Discord hide.

**Whole database copies:** A provider backup or another copy of the whole database
keeps the old leaderboard confirmation, which this archive leaves out. Close the copy
before either service reads it: see
[Close a copy of the whole database](runbook.md#close-a-copy-of-the-whole-database).

**v23 rollback:** Older binaries refuse v23 archives. Keep a build that reads
v23 to recover the journal position on a fresh target.

**v22 rollback:** A binary that writes v21 refuses v22 archives. Before you
roll back past v22, keep a v21 archive or a build that reads v22. A v21 archive
does not protect favorite and playlist ids on a fresh target (see below).

The manifest carries per-table `{name, columns, column_types, count}` taken
inside one `REPEATABLE READ` transaction, the `events` high-water mark, the
source's applied migrations and `sequenceMarks`: for every serial, identity and
standalone settings allocator, `{table, column, lastValue, isCalled, increment}`
read from the sequence itself. From v22, the manifest must include marks for
`music_favorites.id` and `music_playlists.id`. From v23, it must also include
`rollback_journal.id`. The rows of all three tables stay excluded.
Rows cannot show values that were handed out and then deleted; the marks can.
Sequences are not MVCC, so a mark is the position when the dump read it, at or
beyond every value in the snapshot. The backup login in `TWO_DATABASE_URL`
needs `SELECT` on all those sequences, including `music_favorites_id_seq`,
`music_playlists_id_seq` and `rollback_journal_id_seq` when present. It needs
no read access to the three excluded tables. It also needs `SELECT` on the
cutover migration ledger (`_sqlx_migrations`) when that table exists: the
manifest records the applied cutover migrations as restore's evidence for the
0469/0470 replay gates, and an existing ledger the dump role cannot read refuses the
dump rather than recording it as absent. Values are stored in Postgres text-output
form with a `$n::type` cast on restore — faithful for every owned type
without per-type decoding. `column_types` is additive to the legacy envelope.
Port-written row cells are strings/nulls. Frozen legacy v3 dumps have no
`column_types` and carry native numbers/booleans; these decode to bound
PostgreSQL input using the target's type, never silently to NULL. JSON-looking
TEXT stays unchanged, and native JSON cells serialize for JSON/JSONB targets.
Unsupported composite cells refuse; see `crates/core/tests/fixtures/README.md` for scope
and actual frozen-writer fixture provenance.

Input is streamed with separate caps: 1 GiB compressed **and decoded**,
8 MiB per decoded line/cell envelope, and 256 MiB of conservatively accounted
retained data (keys plus per-value overhead). Highly compressible input is
refused before unbounded line-buffer growth, not just by compressed metadata.
These budgets also define the writer's supported output: a dump that the same
build cannot inspect is not eligible for successful publication, retention or
upload. Complete output is validated under a unique non-backup temporary name,
flushed/fsynced, then atomically renamed without replacing an existing archive;
the parent directory is fsynced before reporting success. Publication requires
Linux/filesystem support for `renameat2(RENAME_NOREPLACE)` and fails closed if
unsupported. A failed write or validation leaves existing published recovery
points untouched; a crash may leave a temporary file, but retention and drill
selectors ignore it.

### Coverage and recovery semantics (v4, v5, v6, v7, v8, v9, v10, v11, v12, v13, v14 and v15)

`DUMP_TABLES` in `crates/core/src/backup/dump_file.rs` is the single ordered
inventory for both dump and restore. It includes **104 durable tables from the
current cutover migrations**, including the bot-owned website-contract backing
tables, the member-moderation ledger, the self-role send receipts
(`self_role_exchanges`) plus their uncertainty baselines
(`self_role_exchange_baselines`), the automod delivery claims, the gateway
boot directives, the member-erasure audit, the internal clock high-water
mark, the voice configuration tables, the accepted voice-room create history
(`voice_create_reservations`), the owner-grant journal (`voice_owner_grants`,
pending and completed recipient provenance, restored after `voice_rooms`),
the retention queues
(`retention_guild_purge_queue`, `retention_deletion_requests`), the seasonal
XP projection (`member_season_xp`), the event store (voice capture plus
presence capture plus member-capture deltas plus message/reaction capture
plus thread lifecycle plus stage/interaction-observe/audit-log capture plus
invite/scheduled-event capture)
(`event_store`: 0427 voice, 0428 presence, 0429 thread lifecycle, 0430
message/reaction capture, 0431 stage/interaction-observe/audit-log capture
plus 0432 member-capture deltas plus 0439 invite/scheduled-event capture)
the stream go-live ledger (`stream_live_claims`: 0440/0443), guild game-activity
aggregates (`game_activity_guild_aggregates`: 0441/0442), the assistant
monthly-cap ledger (`assistant_monthly_builds`: 0446/0447), the
scheduled-event epoch-claim guard (`scheduled_events_claim`: 0450/0451) and
its delete tombstones (`scheduled_events_tombstone`: 0452/0453) and the
admin API token registry (`admin_api_tokens`: 0456/0457, named-holder and
90-day lifetime repair 0464/0463), the event voice pair
(`event_voice_channels`, `event_voice_presence`: 0455), plus starboard
configuration, distinct starrers and post state (`starboard_config`,
`starboard_starrers`, `starboard_posts`: 0458/0459), plus giveaway definitions,
entries and draw rounds (`giveaways`, `giveaway_entries`, `giveaway_draws`: 0460/0461),
plus the non-member event instance lifecycle, order and revocation evidence
(`event_instance_windows`: 0472), plus dormant event attendance storage
(`event_attendance_windows`, `event_voice_sessions`: 0480).
The admin token registry adds no table or archive version:
new dumps discover `holder_id` / `holder_kind` dynamically. Populated
pre-holder archives refuse transactionally on the required authority columns
instead of inventing holders; older readable archives that omit the table
retain their versioned clearing behavior.
`OPTIONAL_LEGACY_TABLES` is empty: the coverage
test fails if a covered table is not migrated. A dump from a fresh Rust schema
has 118 table entries. A missing current table refuses a dump/restore: migrate
the target first.
All v3–v16 archives may also omit the attendance tables (`V17_ADDED_TABLES`).
All v3–v17 archives may omit the Voice Seeding tables (`V18_ADDED_TABLES`).
Each readable version requires its historical inventory and waives only
versioned additions introduced later:

| Version | Tables it may omit |
| --- | --- |
| v4 | `V5_ADDED_TABLES` (reservations and privacy controls), `V6_ADDED_TABLES` (event store), `V7_ADDED_TABLES` (seasonal XP and retention queues), `V8_ADDED_TABLES` (stream ledger), `V9_ADDED_TABLES` (game-activity aggregates and assistant monthly-cap ledger), `V10_ADDED_TABLES` (epoch-claim guard), `V11_ADDED_TABLES` (delete tombstones), `V12_ADDED_TABLES` (token registry), `V13_ADDED_TABLES` (event voice pair), `V14_ADDED_TABLES` (starboard tables), `V15_ADDED_TABLES` (giveaway tables), `V16_ADDED_TABLES` (event instance windows) |
| v5 | `V6_ADDED_TABLES`, `V7_ADDED_TABLES`, `V8_ADDED_TABLES`, `V9_ADDED_TABLES`, `V10_ADDED_TABLES`, `V11_ADDED_TABLES`, `V12_ADDED_TABLES`, `V13_ADDED_TABLES`, `V14_ADDED_TABLES`, `V15_ADDED_TABLES` (giveaway tables), `V16_ADDED_TABLES` (event instance windows) |
| v6 | `V7_ADDED_TABLES`, `V8_ADDED_TABLES`, `V9_ADDED_TABLES`, `V10_ADDED_TABLES`, `V11_ADDED_TABLES`, `V12_ADDED_TABLES`, `V13_ADDED_TABLES`, `V14_ADDED_TABLES`, `V15_ADDED_TABLES` (giveaway tables), `V16_ADDED_TABLES` (event instance windows) |
| v7 | `V8_ADDED_TABLES`, `V9_ADDED_TABLES`, `V10_ADDED_TABLES`, `V11_ADDED_TABLES`, `V12_ADDED_TABLES`, `V13_ADDED_TABLES`, `V14_ADDED_TABLES`, `V15_ADDED_TABLES` (giveaway tables), `V16_ADDED_TABLES` (event instance windows) |
| v8 | `V9_ADDED_TABLES`, `V10_ADDED_TABLES`, `V11_ADDED_TABLES`, `V12_ADDED_TABLES`, `V13_ADDED_TABLES`, `V14_ADDED_TABLES`, `V15_ADDED_TABLES` (giveaway tables), `V16_ADDED_TABLES` (event instance windows) |
| v9 | `V10_ADDED_TABLES` (epoch-claim guard), `V11_ADDED_TABLES` (delete tombstones), `V12_ADDED_TABLES` (token registry), `V13_ADDED_TABLES` (event voice pair), `V14_ADDED_TABLES` (starboard tables), `V15_ADDED_TABLES` (giveaway tables), `V16_ADDED_TABLES` (event instance windows) |
| v10 | `V11_ADDED_TABLES` (delete tombstones), `V12_ADDED_TABLES` (token registry), `V13_ADDED_TABLES` (event voice pair), `V14_ADDED_TABLES` (starboard tables), `V15_ADDED_TABLES` (giveaway tables), `V16_ADDED_TABLES` (event instance windows) |
| v11 | `V12_ADDED_TABLES` (token registry), `V13_ADDED_TABLES` (event voice pair), `V14_ADDED_TABLES` (starboard tables), `V15_ADDED_TABLES` (giveaway tables), `V16_ADDED_TABLES` (event instance windows) |
| v12 | `V13_ADDED_TABLES` (event voice pair), `V14_ADDED_TABLES` (starboard tables), `V15_ADDED_TABLES` (giveaway tables), `V16_ADDED_TABLES` (event instance windows) |
| v13 | `V14_ADDED_TABLES`: `starboard_config`, `starboard_starrers`, `starboard_posts`, `V15_ADDED_TABLES` (giveaway tables), `V16_ADDED_TABLES` (event instance windows) |
| v14 | `V15_ADDED_TABLES`: `giveaways`, `giveaway_entries`, `giveaway_draws`, `V16_ADDED_TABLES` (event instance windows) |
| v15 | `V16_ADDED_TABLES`: `event_instance_windows` |
| v16 | No additional omissions |
| v17 | No additional omissions |
| v18 | May omit Steam erasure cutoffs |
| v19 | Full inventory. Restore clears derived Steam links and games and keeps the latest erasure cutoff from the archive or destination. |
| v20 | Adds music erasure cutoffs. Restore keeps the latest cutoff for each guild and member digest. Favorites and naming preferences are excluded from logical archives and cleared on restore. |
| v21 | Adds guild event templates and reminder rules. Restoring a v20 or earlier archive clears these guild settings and returns reminders to their default timing. |
| v22 | Full inventory. Adds the id positions of music favorites and playlists, without their rows. |
| v23 | Adds the position of `rollback_journal.id`. Journal and watermark rows stay excluded. |

These are narrow waivers, not permission to omit arbitrary tables. An
incomplete new archive refuses at inspection. The frozen 85-table v4 fixture
is unchanged from before these additions. Each version may omit only the later
additions listed in its row above. In particular, only v4–v8 may omit the v9
`game_activity_guild_aggregates` and `assistant_monthly_builds` tables; v9 and
later require both. The separate `guild_counters` table is never waived.
Restoring an older archive clears
destination rows for every omitted later table instead of retaining unrelated
target state. Restoring v8 without the two v9 tables clears their destination
rows; it cannot recover assistant usage that predates its persistence.
Restoring v9 without the claim guard clears the guard, the tombstones and
the registry and event voice pair; the mirror re-fences on the next winning fetch. Restoring a
claim-only v10 clears the tombstones, registry and event voice pair while keeping the
epoch fence. Restoring a tombstone-only v11 clears issued tokens; they must
be re-issued, since secrets are shown once and cannot be re-derived. Use a
v12 recovery point to preserve the monthly cap, both mirror fences and the
issued tokens. Restoring v12 without the event voice pair clears both
tables; the next tick re-claims open instances, but archived presence spans
are lost. Use a v13 recovery point to preserve claims and spans. Use v14 to
preserve starboard settings, starrers and post records too. Restoring a pre-v14
archive clears those three tables, so the board is off until configured again.
Restoring v14 clears giveaway definitions, entries and draw rounds while
preserving starboard, event voice and issued tokens. Use v15 to preserve giveaways.
Restoring v15 clears `event_instance_windows` and never backfills it: a
binding or timestamp alone cannot prove a live window, so a restored pre-v16
recovery point fails closed (no instance is treated as live, and the revocation
and order fences are gone) until a fresh accepted Discord observation
re-establishes each instance. Use v16 or later to preserve that evidence.

On a target with migration 0475, an archive that lacks
`event_instance_windows.attendance_recovered_at` receives a restore-time
timestamp for each restored window. Restore uses the archive's column list.
Higher migration versions can precede 0475 in an applied ledger, so use exact
version membership when checking for 0475.

Older archives without attendance clear both tables in the restore transaction
without backfill. The migration enables neither capture nor attendance reads.
Version 18 archives preserve Voice Seeding stats, badges, preferences, Spark detail and beacons.
Older archives clear these rows. Before reopening a restored service, reapply authorized erasures
(not the ones that a [rollback import](rollback-delta.md#members-who-were-erased-or-opted-out) repeats),
reconcile visibility preferences and run detail expiry. After Voice Seeding collects data, use a
0483-compatible build and v18 archive. Tombstone `deleted_at` cells must be real dates in
exact `YYYY-MM-DDTHH:MM:SS.sssZ` form: inspection refuses missing, null,
non-string or noncanonical values before restore opens a write transaction.
Rollback-delta import enforces the same rule during parsing and revalidates the
whole batch before applying constructed import rows. Values are not normalized;
unrelated tables keep their existing timestamp behavior.
An optional legacy table may be absent only when there are no archived rows for
it. Nonempty legacy data without a matching target table refuses **before any
truncate**, rather than silently discarding it.

Application tables excluded in `EXCLUDED_TABLES` include `xp_cooldowns`
(short-lived award throttles; restore clears target cooldowns),
`discord_send_admission` (per-credential lane state that a recovered process
re-learns), `gateway_onboarding_jobs` (a restart-recovery
queue bound to a gateway session) and `automation_command_registry_resync`
(the pending registry-publication marker; a recovered process republishes
the complete custom-command set on boot regardless). `voice_heat_hours` is
also excluded: it is derived calibration, not source data. Restore clears it
in the same transaction without `CASCADE` if the table exists, and skips it
on older targets. A failed restore leaves it unchanged. Restore also clears
`backfill_metadata_daily_counts` and its `history-metadata:` cursors together
so an authorized historical import can rebuild a consistent window. The store
chain's `rollback_journal` and `rollback_watermarks` are excluded too: the journal is append-only
cutover evidence, and restoring pre-backup watermarks could mark
post-backup writes as already journaled, silently breaking rollback coverage.
The gateway journals each `events` row in the transaction that inserts it, on
one of two paths:

- A dispatch with no job, capture, lifecycle row, music departure, bot mark or
  invite snapshot goes through the `gateway_apply_funnel()` trigger
  (`crates/cutover/migrations/0503_gateway_funnel_commit.sql`). One call covers
  up to four consecutive dispatches and journals all their rows in one bulk
  insert. If that step fails, the trigger retries each row on its own.
- Every other dispatch goes through `crates/cutover/src/gateway_session.rs`,
  which journals each row with `journal::record_in` under its own savepoint.

On both paths, a row that cannot be journaled is logged as a warning and its
event is kept. [`rollback-delta`](rollback-delta.md) can still export that
event, because it compares `events` with the backup file, or uses `recorded_at`,
and not the journal.

A stored milestone that moves to an earlier message has its own kind of entry,
`JournalOp::MilestoneMove`: the `events` row id and nothing else. The gateway
writes one for the first three messages. The message and log backfills write one
for those and for the first voice visit. A rollback does not undo it. It restores
the backup and then takes the row from the live database, with
[`rollback-delta`](rollback-delta.md). The table has no name for a fourth kind, so
the entry is stored as an `update` without a pre-image. Every other update or
delete still needs a pre-image, for writing and for reading.

The moves that one message causes and their entries commit together, or none of
them does. If the database refuses one, somebody else holds one of the member's
milestones, or another lock takes longer than half a second, the milestones stay as
they are and the message waits. The gateway commits the rest, and with it a note in
`backfill_cursors`: the row id of one of the member's milestones, the message time
and the channel. The bot tries these messages again when it starts and every 30
seconds, and stops at the first that fails again. The note goes in the transaction
that moves the milestones. While messages wait, the bot logs `late_messages_waiting`
with their number.

A backfill that moves a milestone waits at most two seconds for each lock, because it
can hold rows that the bot needs. If that is not enough, it prints `write failed` and
stops. Run it again.

A backup leaves these notes out. In a rollback, [`rollback-delta`](rollback-delta.md)
takes them from the live database. If only the backup is left, they are lost with
everything else since then, and those milestones stay on the later message. A restore
keeps a note that is already in the target only if the backup has the same row for it.

If the note can't be written either, somebody else holds the member's row in
`members` for too long, or the connection is lost, the whole gateway commit fails, the
saved position stays where it was, and the bot stops. The next process asks Discord to
resume from that position. If Discord accepts, it sends that message and the later
ones again. If Discord refuses, the bot starts a new session, and those messages are
lost.

Migration ledgers (`_sqlx_migrations`, `schema_migrations` and the store
chain's `_two_bot_migrations`) describe target DDL and are never restored.
The dormant `live_sequence_watermarks` table is also excluded. Restore
preserves the target's watermark because an archive can predate deltas the
hub already accepted. Before enabling a producer after database replacement
or point-in-time recovery, reconcile the durable watermark with the hub.
Application archive restores preserve the destination's `event_social_deliveries`
ledger so an older archive cannot rewind accepted publications. For replacement
databases, restore the ledger from a native database backup and keep the
receiver's durable idempotency keys available while retrying delivery.
It also preserves the destination's `retention_alerts` and `retention_purge_checks`.
A restored purge gets a new `removal_id`, so nothing says that an alert covers it, and
it raises its alert again. So does a row that a late return left in the queue.
A replacement database starts without both tables, and the archive does not have them.
Before you retire the old database, copy them with
`pg_dump --data-only -t retention_alerts -t retention_purge_checks` and load that before
the bot starts. The alerts keep their IDs, so the receiver recognizes those it has. If
the old database is lost, no copy shows which alerts were waiting. The responsible person
then reviews the held and overdue purges in the `retention_run` lines since the last
alert that the receiver completed.
Replay guards, idempotency records, gateway sessions, lease-bearing durable
tables and audit history are **not** ephemeral exclusions. Derived `web_v1`
views contain no independent table data; the website service's own separate
database is out of scope. The migration-backed coverage test compares real
tables against these classifications, so adding an unclassified table to
either chain fails CI: the cutover chain is migrated for real, and the store
chain (`crates/store/migrations`) is text-scanned for `CREATE TABLE`, so a
new store table without a dump/exclude decision is refused rather than
silently omitted from the backup.

For an installed `web_v1.contract_meta` view (or its schema-qualified
counterpart), restore keeps the destination's recorded `contract_version`,
even if the archive contains an older version or no metadata row. Restore
still validates and replays the archive's `guild_id`; it never keeps the old
destination guild ID. If the view exists but its metadata row is missing,
restore refuses before writing instead of guessing the installed version. Use
a fresh migrated target with intact contract metadata. A migrated target without
the view uses the archived metadata. Replay and version preservation commit
together, so invalid metadata rolls back the restore.

v3 must contain its original 22 table entries. It can lack later tables, but
restore clears their old target rows and emits a warning in both dry-run and
real-restore CLI output. If the archive lacks `guild_settings_revision`,
restore initializes `(TRUE, 0)` so subsequent settings writes work. If the
archive has no contract metadata row but the target has a version to preserve,
restore initializes a singleton with that version and no stored guild ID.
`RestoreReport.initialized_tables` and the CLI identify these baselines as
**not archived data**. No settings values, rank ladder or other application
history are synthesized.

Restore ignores manifest ordering and inserts parents before children using the
inventory. It acquires explicit `ACCESS EXCLUSIVE` table locks and truncates the
owned set in one transaction, **without CASCADE**. It temporarily disables only
`trg_guild_settings_revision` and `trg_guild_settings_audit_append_only`, preserving
archived revision and audit rows exactly; their original enable modes are
restored before commit. FK, CHECK and other triggers remain active. An explicit
restore role must already own these tables/sequences (or have equivalent existing
authority); this implementation grants **no** runtime privileges. Run restoration
with application writers stopped and rehearse into an isolated test target.

Serial and identity sequences are discovered from the **target catalog**, not a
hardcoded list of `id` columns or untrusted archive sequence names. This includes
`internal_idempotency.intent_id` and `internal_action_log.audit_id`. The standalone
`guild_settings_version_seq` and `guild_settings_cas_seq` are also restarted.
Archive marks are matched to target sequences by `(table, column)`; a mark never
names a sequence. The ban-ownership `moderation_member_bans.generation`
sequence resumes past restored `moderation_scheduled_unbans.retry_generation`
queue tickets drawn from it, not only past restored generations; the first
source names the allocator and supplies its archive mark. The truncate does
**not** `RESTART IDENTITY`. Each allocator resumes at the furthest of its
configured start, one step past the restored rows, the archive's mark and the
target's own position, in the sequence's direction and within its bounds. A
restore therefore never reissues a value the source or the target handed out,
including one whose row was deleted. That
matters beyond the database: `community_scorecard_runs.watermark` is a
`community_facts.id`. Exhaustion, or a mark running the other way from the
target, refuses and rolls back.

A restore ends every [proof of a stay](onboarding-operator-guide.md#a-message-needs-proof-of-the-stay).
`members.stay_proven` and `gateway_sessions.verified_checkpoint` are not archived, and
the welcomes and goodbyes in the target's queue lose their proof. The archive can
bring back the record of a member who was erased or opted out after it was written.
It also holds the gateway session. If the archive is at most 15 minutes old, the next
start resumes that session and processes who left since, but records nobody new from
it. Before the gateway starts, repeat the later erasures and opt-outs, as
[the operator guide](onboarding-operator-guide.md#restored-databases) says. You need the
database that was in use until the restore. The guide also has the extra step for a
native PostgreSQL restore.

The CAS allocator (`guild_settings.cas_version`, descending) moves past the
archive's mark **before** the inserts assign fresh tokens, so no restored row
receives a token a client of the source may still hold. `ALTER SEQUENCE RESTART`
is transactional, unlike `setval`: a failed restore leaves every allocator where
it was. Identity `GENERATED ALWAYS` columns use `OVERRIDING SYSTEM VALUE` during
inserts.

An archive without `sequenceMarks` (frozen v3, or v4 written before marks
existed) carries no deleted-top high-water. Restore logs a warning and
resumes past the restored rows and the target's own position only, so it does
**not** meet the allocator gate on a fresh target. A mark covers allocations up
to the dump: take a cutover or recovery dump with writers stopped.
`scripts/rollback_readiness_probe.py` checks the serial, identity and both
standalone sequences against those marks. It fails when a live position is past
its mark or has none, which a new dump fixes.

The rows of `music_favorites` and `music_playlists` are never archived, but
their ids outlive them. The music Worker holds tokens made from favorite ids, and
members type playlist ids into `/music playlist`, so a reused id could validate
an old token or select a different playlist. Archives from v22 carry both positions,
and restore moves both sequences like any other allocator. A v21 or older archive
cannot. An in-place restore from one keeps the target's positions, but a fresh
target counts from 1 again. Restore and `--dry-run` then print a warning, and
`scripts/rollback_readiness_probe.py` fails if either sequence was ever used. To
fix that, take a new backup.

Rollback deltas carry journal ids. If a fresh target reuses an id, the importer
can skip a different row with the same id. A v23 restore resumes past the
source's issued ids and keeps any higher target position. A v22 or older archive
lacks that position. Restore and `--dry-run` name the missing `rollback_journal.id`
in a warning. If the live journal has issued ids, the probe rejects such an
archive. Take a new backup with the writers stopped.

Restore never moves the sequences of other excluded tables. The probe accepts
that for `gateway_onboarding_jobs.id`, because the id is not used outside the bot.

The probe still reads every live sequence, including that one. A login that also runs
the live query from `--print-sequences-query` needs `SELECT` on
`gateway_onboarding_jobs_id_seq` in addition to the dump role's grants. `USAGE` is not
enough. Without it, the `sequences` check fails and names the sequence. The backup
itself does not need this grant.

A restore or a rollback import sets the next id of a sequence without allocating
it, and `pg_sequences` shows such a sequence as never used. The probe therefore
reads each sequence itself and counts every id before the next one as issued.

After upgrading, run the SQL from `--print-sequences-query` again and replace
the JSON file you pass to `--sequences`. The probe rejects older results because
they cannot distinguish an unused sequence from a restarted one.

PostgreSQL behavior references:
- [Serial/identity ownership discovery](https://www.postgresql.org/docs/16/functions-info.html)
- [Transactional RESTART semantics](https://www.postgresql.org/docs/16/sql-altersequence.html)
- [Identity override](https://www.postgresql.org/docs/16/sql-insert.html)

### Moderation history fence and expiry quarantine (TOG-10078)

`moderation_member_bans` (acceptance, insertion-order generation and
prepared/rejected fences) is appended after the frozen v3 prefix and read in the
same repeatable-read snapshot as scheduled unbans and idempotency. **Restore
refuses any destination with member ban, scheduled-unban, audit, idempotency,
warning or channel-execution history**, after locking every replaced table and
before truncation, so concurrent writes cannot slip through; no `CASCADE`
bypass removes unrelated evidence. Preserve the existing database; use a fresh
migrated target, not a manual deletion of evidence to satisfy this
precondition. This deliberately avoids guessing how to merge incompatible
ownership generations or forgetting post-backup PUT/DELETE evidence. Other
bot-owned tables are still replaced.

Every imported staged, pending or running expiry is **quarantined**, including
one with matching accepted ownership. A snapshot's accepted tempban cannot
prove current Discord ownership: a newer permanent ban may have superseded it
after the backup. The file keeps the original states; restored acceptance,
generations, reasons and timestamps remain historical evidence, not remote
reconciliation. Ordinary activation/recovery never re-enables quarantined rows.
Imported running DELETEs keep their independent uncertainty fence, original
claim token and timestamps. Resolving one DELETE does not authorize an expiry.

A v3 envelope has no ownership table. A fresh-target restore does not invent
acceptance or order from request IDs or timestamps. The CLI warns in both
dry-run and apply and reports the quarantine count; row-count verification is
data fidelity, **not** moderation-enable approval. Stop consumers and keep
`TWO_MODERATION` off until an authorized reconciliation considers the original
snapshot **and preserved destination history**, proves the actual remote
outcomes/order, and records expiry dispositions before any activation. Consumer
shutdown alone is not remote reconciliation. No automatic release or
destructive in-place override is provided by this slice.

### Pre-0469 voice command restrictions

Backups taken before migration 0469 can hold per-command voice restrictions
only in the legacy `voice_command_roles` / `voice_command_role_members`
tables. The command gate reads only `voice_access_controls.command_roles`,
so after loading the rows restore replays the 0469 translation over them —
same recognised-command filter (unknown legacy command names are dropped)
and same merge rule (a command already restricted in
`voice_access_controls` keeps its enforced role list) — then empties the
legacy tables so the move happens once. The row-count check expects the
legacy tables empty and any inserted `voice_access_controls` guild rows on
top of the manifest count; the CLI names the translation in both dry-run
and apply output.

The replay runs only for archives whose recorded cutover migrations
(`cutoverMigrations` in the manifest, written from the source's
`_sqlx_migrations` ledger) prove the source had **not** applied 0469.
After 0469, `/import` mirrors restrictions into both stores but `/access`
updates only the gate's, so a post-0469 archive can hold a legacy row for
a restriction an admin has since lifted; those archives restore both
voice stores verbatim and the lifted restriction stays lifted. Archives
written before the evidence field existed carry no proof either way and
replay fail-closed; the restore report and CLI name the translated counts,
so check them after restoring such an archive taken shortly after 0469
shipped and re-lift anything the translation reinstated.

### Pre-0470 voice creation switch and command role

Backups taken before migration 0470 can hold the guild-wide voice creation
switch and command role only in `voice_guild_settings.creation_enabled` /
`command_role_id` (written by `/import`). The runtime gates read only
`voice_access_controls.room_creation_enabled` / `required_role_id`, so after
loading the rows restore replays the 0470 translation over them, right after
the 0469 one — same tighten-only merge (creation stays off if either store
says off; a role already enforced wins over the imported one) — then syncs
the legacy columns back to the enforced values, as 0470 does, so the
previous binary's `/export` after a backout shows what is enforced. Only
legacy rows that can tighten merge; a missing `voice_access_controls` row
already means the permissive defaults. The row-count check expects any
inserted `voice_access_controls` guild rows on top of the manifest count;
`voice_guild_settings` keeps its rows (only the two mirror columns change),
the report names how many guilds the replay tightened, and the CLI names
the translation in both dry-run and apply output.

The evidence gate is the 0469 one at version 470: the replay runs only for
archives whose recorded cutover migrations do not prove 0470 was applied,
so an archive taken between 0469 and 0470 replays only this translation.
After 0470 the legacy columns are a mirror `/access` does not keep current,
so a post-0470 archive can hold a switch or role an admin has since lifted;
those archives restore both voice stores verbatim and the lifted gates stay
lifted. Archives written before the evidence field existed replay
fail-closed; the restore report and CLI name the tightened-guild count, so
check it after restoring such an archive taken shortly after 0470 shipped
and re-lift anything the translation reinstated.

### Migration-backed regression suite

`crates/core/tests/backup_schema_roundtrip.rs` creates uniquely named isolated
fixtures through `two_bot_testsupport::TestDatabase` and runs the actual cutover
migrations. CI sets `TWO_TEST_DATABASE_URL` to its passwordless `agent_test`
bootstrap on `agent-testdb`; without that variable the DB test reports a skip,
which is not database verification. Fixture cleanup is awaited. Unit/integration
tests must never use staging or production databases.

On the persistent controller, compiling commands must use the bounded cache
wrapper from the isolated workspace:

```bash
python3 scripts/cargo_cache.py run -- test -p two-bot-core --features db --test backup_schema_roundtrip -- --nocapture
python3 scripts/cargo_cache.py run -- test -p two-bot-core --features db --lib backup::dump_file -- --nocapture
```

A missing/refused/busy pool is **not** permission to run Cargo directly or use a
new target directory. Use the existing ephemeral hosted CI path for compilation
and record the local refusal. Existing synthetic/native-v3 and real-CLI publication
regressions remain in `backup_roundtrip` and `backup_dump_publication`.

## Nightly DB backup — daily 04:17

`deploy/two-bot-next-backup.{service,timer}` runs `two-bot backup`:

1. Parse `TWO_BACKUP_KEEP` **before** dumping — a malformed value aborts the
   run while it is still a no-op (a typo must never prune everything).
2. Dump to `TWO_BACKUP_DIR/two-funnel-<stamp>.ndjson.gz` (default 14 kept).
   Empty event log → exit non-zero **before retention/upload**, preserving
   previous archives: a backup that quietly reports zero events is worse than none.
3. Prune to the newest `TWO_BACKUP_KEEP` files (by mtime).
4. Run `TWO_BACKUP_UPLOAD_CMD` with the file path as its **last** argument
   (the `uploadCmd` contract: suits `cp -t DIR FILE`; point wrapper-needing
   tools at a one-line script). Unset → warn, not fail. The helper runs
   under a 30-minute deadline: on expiry the bot terminates and reaps the
   direct child it spawned and fails the run (exit 1) without deleting the
   archive. The deadline covers that direct child only, not grandchildren
   a helper may detach (no process-group kill).

```bash
sudo cp deploy/two-bot-next-backup.{service,timer} /etc/systemd/system/
sudo systemctl enable --now two-bot-next-backup.timer
systemctl list-timers two-bot-next-backup     # when it next runs
sudo systemctl start two-bot-next-backup      # run one now
journalctl -u two-bot-next-backup -n 30       # what it did
```

## Unit bounds and failure signal

Every `deploy/*.service` is bounded and loud. These are templates; shipping the
directives installs nothing and starts no timer (host installation stays with the
Operator). `scripts/test_deploy_units.py` lints every unit, so a new or edited
unit that drops a directive fails CI naming the file. The lint also pins
`Type=oneshot` (the start bound only applies to oneshot units) and refuses
`TimeoutSec=` and `SuccessExitStatus=`/`RestartForceExitStatus=` overrides,
which would silently drop the bound or the failure hook.

| Unit | `TimeoutStartSec` | Why this long |
|---|---|---|
| `two-bot-next-backup.service` | 2 h | dump plus the 30-minute upload deadline |
| `two-bot-next-guild-config-backup.service` | 2 h | Discord REST reads plus two sequential uploads (snapshot and drift report, 30 min each) |
| `two-bot-next-restore-drill.service` | 2 h | scratch provision, migrate and restore |
| `two-bot-next-failure@.service` | 30 s | the handler only writes one log line |

Without a bound, a hung oneshot stays "activating" forever and its timer skips
every later run. On expiry systemd kills the run and the unit goes `failed`.

**Consuming the signal.** Each of the three units sets
`OnFailure=two-bot-next-failure@%n.service`. A failed, timed-out or refused run
starts that template, which writes one `crit`-priority journal line tagged
`two-bot-next-unit-failed`: `unit failed: <unit> - inspect with journalctl -u <unit>`.
Alert on that tag (any journal shipper that filters on priority or tag) or on
`systemctl --failed` / the unit's `failed` state. The handler reads no
credential, touches no database and sends nothing off the host; delivery to a
person is the alerting layer's job. Install it next to the other units:

```bash
sudo cp deploy/two-bot-next-failure@.service /etc/systemd/system/
journalctl -t two-bot-next-unit-failed --since -2d    # recent failures
```

**Drill archive age.** The drill refuses to restore an archive older than
`TWO_RESTORE_DRILL_MAX_ARCHIVE_AGE_S` (unit default `172800`, 48 h: one missed
nightly run), measured from the newest `two-funnel-*.ndjson.gz` file's mtime. The
check runs in the unit's shell script before `restore-drill` allocates any
database, so a stopped nightly backup cannot pass against an old file. It prints
one JSON line and, on refusal, the next action on stderr, then exits 1 (which
fires `OnFailure=`):

```json
{"verdict":"refuse","code":"archive_stale","archive_age_s":9000000}
```

| `code` | Verdict | Next action |
|---|---|---|
| `archive_fresh` | pass | none; the restore proceeds |
| `archive_stale` | refuse | the nightly backup stopped: `journalctl -u two-bot-next-backup`, fix it, take a fresh backup, rerun the drill |
| `archive_missing` | refuse | no archive exists (`archive_age_s` is `null`): run the backup service first |
| `archive_unreadable` | refuse | the archive cannot be inspected or opened for reading: check backup directory permissions and file ownership |
| `archive_from_future` | refuse | the file is dated ahead of the host clock: check the clock |
| `max_age_invalid` | refuse | set the variable to a positive whole number of seconds (no leading zero, at most 9 digits) |

The check is read-only and repeatable, and prints no archive name, path or secret.
Never `touch` an archive to make the drill pass: the age is the point.

## Off-box destination

`two-bot backup-upload <file>` PUTs one dump via SigV4 single-PUT. Canonical
and signed headers are sorted alphabetically, per
[AWS's signing specification](https://docs.aws.amazon.com/IAM/latest/UserGuide/create-signed-request.html#create-canonical-request).
Tests pin AWS key derivation, an independently calculated complete PUT signature,
and a loopback verifier that rejects noncanonical order before re-deriving HMAC.

| Variable | Required | Meaning |
|---|---|---|
| `TWO_BACKUP_S3_ENDPOINT` | yes | `https://…` with a host, no userinfo/query/fragment/backslash, valid port (plain `http` only to loopback, path prefixes kept, else refused) |
| `TWO_BACKUP_S3_BUCKET` | yes | validated bucket name (a stray slash would retarget the write) |
| `TWO_BACKUP_S3_ACCESS_KEY_ID` | yes | — |
| `TWO_BACKUP_S3_SECRET_ACCESS_KEY` | yes | never logged; only `bucket/key` + etag reach the journal |
| `TWO_BACKUP_S3_REGION` | no | default `auto` (what R2 wants) |
| `TWO_BACKUP_S3_PREFIX` | no | normalised to one trailing slash |
| `TWO_BACKUP_S3_TIMEOUT_MS` | no | default 300000 |

Every misconfiguration is a refusal naming the variable, never a default:
an uploader that guesses a bucket reports success and recovery finds nothing.

## Guild-config backup — daily 04:31 UTC

`deploy/two-bot-next-guild-config-backup.{service,timer}` runs
`two-bot guild-config-snapshot`: assert the token is the `Owen QA Test`
application (live/superseded tokens refused, nothing contacted), assert the
guild is TWO Staging, capture roles/channels/overwrites/settings/emoji
(CDN fetch honours `GUILD_CONFIG_CDN_BASE`), seal the snapshot (TOG-3513),
write snapshot + drift report atomically (fsync + rename, `0600`), re-read
and re-verify hash + seal, then upload **both** via
`TWO_GUILD_CONFIG_UPLOAD_CMD` (or `TWO_BACKUP_UPLOAD_CMD`). A local-only
snapshot is an error, not success. Each upload shares the 30-minute
bounded-helper contract from the nightly backup above: a hung helper is
terminated and reaped (direct child only), the run fails, and both files
stay on disk. The snapshot + drift report land in
`TWO_GUILD_CONFIG_BACKUP_DIR` (default `./guild-config-backups`;
`cmd_guild_config_snapshot` in `crates/bot/src/backup_cli.rs`; usage in
`print_server_usage` in the same file).

Both guild-config commands first read `CREDENTIALS_DIRECTORY/discord_staging_token`
(the service's `LoadCredential` contract). Only an absent credential/no configured
directory permits the deliberate `DISCORD_STAGING_BOT_TOKEN` fallback. Empty,
invalid or unreadable credentials refuse without substitution or token logging.
Restore preflight uses the **live capture**, not saved permissions/hierarchy;
removed authority refuses before writes, and newly granted authority is honored.
Surviving role/channel/category IDs take precedence over names, preserving role
membership and channel history through renames. Name fallback must be unique
and unclaimed. Plans compare literal-ID overwrite sets without order sensitivity,
repair editable `@everyone` permissions, and validate all resource dependencies
before apply. Hierarchy checks target only planned edits, not unrelated higher
roles; missing managed resources cannot silently become unresolved late writes.

Restore: `two-bot guild-config-restore --snapshot FILE` plans (prints
`WOULD …`); add `--confirm-staging-guild --apply` to write, `--evidence
FILE` for the hash-proven receipt. Snapshots past 8 MiB are refused (exit 2)
before buffering or any Discord read; non-regular `--snapshot` inputs
(devices, FIFOs) are refused the same way. Tampered backups are refused (exit 3)
before any Discord read or write; pre-seal snapshots warn and proceed.
Apply ends with the post-restore hash compared against the remapped source:
mismatch → exit 1 with the residual operations listed.

## Monthly restore drill — 1st, 05:30

`deploy/two-bot-next-restore-drill.{service,timer}` invokes `restore-drill`
for the newest published backup and requires `RESTORE VERIFIED`. **Every run
allocates a distinct fresh scratch database**, applies the same embedded S6
migrations, then prepares seven still-unported legacy archive tables using the
full preserved DDL pinned by an offline provenance regression. This private
scratch-only compatibility layer is not a production migration, feature
initializer or consumer; it adds no roles, grants or backfill. Future S6-owned
schemas remain authoritative (`IF NOT EXISTS`). It then performs the normal
guarded restore and never reuses or drops previous targets. A destination with
moderation history still refuses direct restore, even with `--force`; do not erase
history to pass that guard.

The currently authorized provisioning path is only the disposable
`agent-testdb:5432` service, explicitly empty-password `agent_test` and bootstrap
`postgres`. Production/staging, arbitrary hosts, runtime credentials, URL query
options and inherited libpq `PG*` settings refuse before allocation. No login,
role, membership or Discord consumer is created. Ordinary shipped S6 migrations
can apply their existing scoped grants to an already-present runtime group in
this new test database; the drill adds no special runtime grants or credentials
and changes no existing database. Extending this binding to another environment
requires separate authorization and review, not a URL edit.

Operator installation must provide protected `/etc/two-bot-next/restore-drill.env`
with `TWO_RESTORE_DRILL_BOOTSTRAP_URL=postgres://agent_test:@agent-testdb:5432/postgres`.
The unit does not read shared `backup.env`, source or upload credentials. Its
`StateDirectory` supplies protected `/var/lib/two-bot-next-restore-drills`,
writable under the unit sandbox. The absolute evidence root must already exist;
manual operators must provision a protected retained directory first. The drill
syncs its new child directory entry before database allocation. No service
installation/execution is authorized by this PR.

Each run retains a private archive copy, hashes it with a bounded 32 KiB read
buffer rather than loading the whole compressed archive, and writes exclusive
`planned`, `allocated`,
`migrated` and `verified` JSON receipts as those stages complete. A provisioning,
migration or restore failure records a `failed` classification without raw SQL
errors or credentials; any partially allocated target and completed evidence
remain. Archive-validation failures allocate no database and preserve the private
copy for diagnosis. No prior target, archive or receipt is overwritten or pruned.
The verified receipt includes `dropped_columns` and warns when any archive
columns are absent from the target. `RESTORE VERIFIED` proves per-table row counts,
not that every source column survived; inspect these diagnostics and the retained
archive before accepting data fidelity. Neither receipt nor counts authorize
moderation activation. Capacity/retention decisions require a separate authorized
evidence-preservation policy; do not clear drill history to free a build cache or make the next run pass.

Manual drill (with that explicit scratch authority, no production restore):

```bash
# 1. Is last night's file any good? (writes nothing; TWO_RESTORE_URL optional)
two-bot restore /var/backups/two-bot-next/two-funnel-<stamp>.ndjson.gz --dry-run
# → DRY RUN VERIFIED

# 2. Allocate a NEW migrated scratch target; retain earlier drill evidence.
TWO_RESTORE_DRILL_BOOTSTRAP_URL=postgres://agent_test:@agent-testdb:5432/postgres \
TWO_RESTORE_DRILL_EVIDENCE_DIR=/var/lib/two-bot-next-restore-drills \
two-bot restore-drill /var/backups/two-bot-next/two-funnel-<stamp>.ndjson.gz --confirm-scratch
# → retained evidence <unique directory>, then RESTORE VERIFIED
```

Production restore is **not authorized by this slice**. S6 must establish its
cutover plan and gates separately; these examples are scratch-only.

### Drill evidence — 2026-09-30 (TOG-9881, scratch only)

- Backup: `two-bot backup` against agent-testdb `two_next_backup_test`,
  wrote `two-funnel-20260930T004531Z.ndjson.gz` (1.2 KiB, 14 rows over 22
  tables; tables seeded by the round-trip test). Run with the CHANGES-fix
  build (exact-host loopback allowlist, endpoint path prefix, cell-type and
  size-cap refusals, migration-record propagation, bounded HTTP bodies).
- Dry run: `restore … --dry-run` → `DRY RUN VERIFIED`, 14 rows verified,
  nothing written.
- Restore: `restore … --force` with
  `TWO_RESTORE_URL=postgres://agent_test@agent-testdb:5432/two_next_restore_drill`
  (pre-created 22-table schema) → `RESTORE VERIFIED`, every table `ok`.
- Tamper refusal: crafted sealed snapshot with altered content →
  `refusing tampered backup`, exit 3, zero Discord calls.
- No production or staging services touched; no tokens used (Discord paths
  exercised against in-process fakes in `backup_transport` tests).

### Review-fix verification — 2026-09-30

- `cargo fmt --all --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings`
  and `cargo test --workspace --locked` pass. The default database harness skips
  without its URL; it is not evidence of a database round trip.
- Separately ran `cargo test -p two-bot-core --features db --locked --test backup_roundtrip -- --nocapture`
  with `TWO_BOT_TEST_DATABASE_URL=postgres://agent_test@agent-testdb:5432/two_next_backup_9881_1a7ac99c`:
  one test passed after real dump/wipe/restore, no-ledger dump, malformed-ledger
  refusal and native frozen-writer fixture restore, including sequence restart.
- Seven real-CLI loopback tests verify credential-file-only snapshot loading,
  absent-only fallback, invalid/unreadable credential refusal, and both directions
  of changed live permissions/hierarchy. Positive preflight reaches a deliberately
  refused write sentinel; it does not claim real Discord restore convergence.
- Streaming-budget tests cover a highly compressible oversized line, many small
  lines over the decoded budget, and retained-value overhead. Four loopback
  transport tests pass with alphabetic SignedHeaders required by the verifier.
- Test connections are confined to agent-testdb and loopback HTTP; no production
  or staging service, usable Discord token or off-box bucket was exercised.

### Second CHANGES verification — 2026-09-30

- Clean integrated-tree `cargo fmt --all --check`,
  `cargo clippy --workspace --all-targets --locked -- -D warnings` and
  `cargo test --workspace --locked` pass after preserving current main's
  configuration, voice and gateway integrations. The unrelated dirty manifest
  is excluded from this archived-tree check. Optional database harnesses skip
  without a URL; their default result is not database execution evidence.
- 27 guild-config regressions cover duplicate/renamed role identities, swapped
  channels, renamed categories, parent moves, editable `@everyone`, actual-target
  hierarchy checks, unchanged/reordered overwrite sets and zero-write dependency
  refusals, including public/mutated plans. Discord execution is loopback-only.
- Writer/reader tests accept exact boundaries and refuse one-byte excess for all
  four budgets using reduced caps on the same production accounting paths.
  Full 1 GiB compressed/decoded and 256 MiB retained boundaries were not
  materialized. Real database coverage separately accepts an exact 8 MiB
  complete decoded line (including envelope/newline) and refuses one byte more.
- Separately built the integrated bot, set `TWO_BOT_TEST_BACKUP_BIN` to it, and
  ran the `backup_roundtrip` and `backup_dump_publication` tests with `db` on
  dedicated agent-testdb `two_next_backup_publication_f2561193_final`: both pass.
  The actual CLI child alone receives `RLIMIT_FSIZE=500`; returned EFBIG cleans
  its temporary, while SIGXFSZ leaves only an ignored temporary. Previous valid
  archives survive; failure neither prunes nor uploads; the shipped drill
  selector ignores partial output and a successful retry retains correctly.
- Scratch databases were dropped and verified absent. No parent/global process
  limits, production/staging resources, usable Discord credentials or off-box
  buckets were used. Physical power-loss durability and real Discord behavior
  remain outside this test evidence.
- CodeQL CLI 2.27.1's name heuristic classified the former `account_decoded`
  byte-budget helper as an account-ID source despite its exclusively numeric
  inputs. It is now accurately named `reserve_decoded_bytes`; no logging,
  scanner configuration, alert disposition or dataflow behavior was weakened.
  Public pinned-model evidence is recorded in the author verification report;
  fresh exact-head CI remains required, not an alert dismissal.

## S6 hook (Founding Engineer)

`cmd_restore` does **not** run migrations. Provision the target with the current
`crates/cutover/migrations` schema through the separately authorized cutover path.
Those migrations do not create `rollback_journal`, so also apply
`crates/store/migrations/0406_rollback_journal.sql`, as the restore drill does.
Backup/restore refuses a missing required table rather than migrating implicitly,
and a v23 archive needs `rollback_journal`.
The reader tolerates archived columns the target lacks (`dropped_columns` report,
target types win), but it never silently drops nonempty archived legacy tables
that have no target. Cutover execution and production restore remain separately
gated; this table-coverage slice grants neither authority.
