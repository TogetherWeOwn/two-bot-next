# Next-window delta report for rollback decisions

`rollback-delta` measures the full captured Next delta from the `T_f`
baseline, read-only. It answers the cutover rollback question: how many rows were inserted or updated after `T_f`, per
bot-owned table. It never copies rows forward and never imports anything
back: a reverse import stays out of scope. Code:
`crates/cutover/src/rollback_delta.rs`, CLI:
`crates/cutover/src/bin/rollback_delta.rs`.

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

`--since` is required, RFC3339, and must not be in the future; a missing,
malformed, or future value exits 2 with no database connection attempt.
`TWO_DATABASE_URL` is required; no migrations are applied. Exit **0** means a
complete summary was written; **2** means refused arguments or an export-cap
refusal; **1** means the database could not be opened. Database errors and
URLs are not printed.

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

## Privacy during import

`rollback-delta import --apply` reads opt-outs and receipts from the target
and applies those in the file before replaying activity. File order does
not matter. The offline dry run counts input rows only.

- An active opt-out blocks analytics for that member in that server at any
  age. The import uses the [opt-out rules](privacy.md#member-opt-out-per-user-per-guild),
  including IDs in metadata and keys, either participant in a Spark and
  the starter of a lobby card. It keeps existing open cards for the bot to
  close but skips replaying them. Live audit entries, moderation, safety,
  tickets, settings and other members' activity keep their usual import rules.
- After opt-in, a dated activity must start strictly after the latest
  receipt. Voice sessions use join time. Sparks use the start of the
  starter's solo wait or the joiner's overlap. Any receipt excludes
  snapshots and totals such as `member_levels`, seasonal XP, daily voice
  credit and streaks. An update time cannot separate old activity from new.
- A `privacy_opt_outs` row also purges matching analytics already on the
  target, including Steam snapshots. If there is no receipt at or after
  the suppression, the import records one with actor `rollback-delta`.
  Replaying the file does not duplicate it. A receipt ID conflict that
  would lose a cutoff aborts the transaction. Reconcile the receipts
  before retrying.

The import takes the same table locks as opt-out before checking activity
and holds them through commit. Every import locks `members`, because it ends
the stay proofs there. Importing suppressions also takes the member
locks first. A concurrent opt-out either blocks the replay or purges the
rows that just landed.

The apply report counts rows skipped for privacy per table and in total,
without listing their keys or member IDs. Inserts, already-present rows
and privacy skips add up to the input count. Only already-present rows
can be divergent. `--acknowledge-divergent` never overrides privacy.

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
