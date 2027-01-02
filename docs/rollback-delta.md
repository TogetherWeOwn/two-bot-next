# Next-window delta report for rollback decisions

`rollback-delta` reports how many rows Next inserted or updated after
`T_f` in each measurable bot-owned table. The report and `--export` are
read-only. `rollback-delta import` checks the file offline by default.
With `--apply --allow-live-target`, it puts the export into a restored database,
see [What an import changes](#what-an-import-changes).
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
# With an NDJSON export of every post-T_f row (one {"table", "row"} per line),
# for a rollback to this backup file:
<admitted-slot>/target/debug/rollback-delta \
  --since 2026-09-30T12:00:00Z --backup <the backup file> \
  --export <run-scratch>/rollback-rows.ndjson \
  > <run-scratch>/rollback-delta.json
```

`--backup` takes the file that the rollback restores. Give it with every export.
`T_f` alone is right only if no bot wrote to the database while the backup was
taken. The file also shows who was opted out in it and since when. See
[What the backup file adds](#what-the-backup-file-adds).

Reports and exports require `TWO_DATABASE_URL` and an RFC3339 timestamp
for `--since`. A missing, malformed, or future timestamp causes exit **2**
before the tool connects. Other invalid arguments, a refused backup file and
exports over a limit also cause exit **2**. Exit **0** means success. A failed
connection gives exit **1**. The tool runs no migrations and hides database errors and URLs.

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
   `pg_restore`, or with a tool of your provider. Both `pg_dump` and `pg_restore`
   must end with exit **0**; stop on any error even after rows load, because a partial
   restore can omit triggers (such as the one that keeps opted-out members out of
   `event_store`), foreign keys, or indexes. Do not use `two-bot backup` for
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
as `rollback_journal`, and an import keeps nearly every value that the backup has.

If the source itself holds wrong data, correct it there while the bot is off. A backup
would also take back everything else that happened since. If you cannot read the source
any more, no comparison is possible. Keep the bot off, as
[Restored databases](onboarding-operator-guide.md#restored-databases) says.

## Importing an export

`rollback-delta import` adds the rows of an export to a restored database, and repeats
the opt-outs, opt-ins and erasures since the backup. It is for an authorized cutover
rollback only. A row that the backup already has keeps its values, with a few
[exceptions](#what-an-import-changes). So the bot still starts only after
[the comparison](#before-the-bot-starts-on-a-restored-database).

- Follow the [order of a rollback](#order-of-a-rollback). Skip steps 2 to 5 of
  [Restored databases](onboarding-operator-guide.md#restored-databases). Only servers to
  purge can still need step 4 there, after the import.
- Import before the bot starts on that database, and never after. The bot would give
  new rows the IDs of exported ones, and the import then skips those.
- Take one fresh export from the stopped source, after all privacy actions. An older one
  does not show a later opt-out or erasure, so it can bring those rows back. If you
  imported an older one, import the last one after it.
- Do not repeat an opt-out or erasure by hand on the restored database, neither before
  nor after the import. It can delete new rows of a member who came back.
- Keep the export only for that window, under the retention rules of the source.

Check the file offline first. This writes nothing and needs no database:

```sh
rollback-delta import --file rollback-rows.ndjson
```

Both this check and `--apply` refuse a file over 64 MiB or a line over 1 MiB with exit
**2**. The export writes no larger file. Do not split it, because each part shows only
some of the opt-outs and erasures. Then import it:

```sh
rollback-delta import --file rollback-rows.ndjson --apply --allow-live-target
```

[What an import changes](#what-an-import-changes) explains the exit code.
`--acknowledge-divergent` only turns exit **3** into exit **0**.

## What the comparison proves

`rollback-delta compare` reads `TWO_PREVIOUS_DATABASE_URL` (the source) and
`TWO_DATABASE_URL` (the restored database), each in one read-only snapshot. It writes
to neither.

- It takes the tables and sequences of the `public` schema from both databases.
  There is no list to maintain, so it also compares a table that no other part
  of this guide names.
- It checks each table's columns, primary key, triggers (including enabled state),
  constraints (such as foreign keys), and indexes (including validity), and
  compares every column of every row by SHA-256. A sequence may be ahead of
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
- An `events` row counts with `--backup` unless the file has it with the same
  message time. Without `--backup` it counts by `recorded_at`, or by the journal
  entry of its move, from the millisecond of `T_f` on. A milestone can move to an
  earlier message that arrives late, and its row then keeps its `recorded_at`.
- A `members` row also counts if one of the member's `events` rows counts. Its
  columns hold message times, not write times. A message that was sent before
  `T_f` and stored after it does not show in them.
- A late message that waits for its milestone (see [backup.md](backup.md)) counts
  whenever it was noted, also before `T_f`, because no backup has these notes. It
  counts only while its `events` row exists, so not after its member was removed.
  They are the families `late-message:` in `backfill_cursors`. The other families
  there count by `updated_at`.
- The NDJSON export refuses rather than truncates when any table exceeds
  50,000 post-`T_f` rows, so a mis-set `--since` cannot silently spill a
  partial window into a rollback decision. It also refuses when the file would be larger
  than 64 MiB, because the import takes no larger one.
- Some rows are in every export, whatever their time, and the report does not count
  them. They are all rows of the tables that show a removal or who is opted out:
  `steam_member_erasure_fences`, `member_erasure_audit`, `retention_deletion_requests`,
  `privacy_opt_out_audit` and `privacy_opt_outs`. They count towards both limits, so with
  more than 50,000 rows in one of these tables there is no export, whatever `--since` is.
  Each receipt of an opt-out also says
  whether the member is still opted out (`still_opted_out`), since when
  (`opted_out_since`) and when the live bot last saved its position (`bot_ran_until`).
  With `--backup` it also has two values from that file: since when the member is opted
  out there (`opted_out_in_backup`), and when the bot had last saved its position
  (`bot_ran_until_backup`).
  It also repeats the newest receipt of the member, if that is another one (`newest`).
  The row of an opt-out has the same notes and that receipt.
  Each receipt of an erasure repeats the row of `steam_member_erasure_fences` that was
  stored right before it (`fence`). The export also has every row that the
  live database still has of a member who was removed after `T_f`. The import needs
  them, see [Members who were erased or opted out](#members-who-were-erased-or-opted-out).
  So the file names members who asked for a deletion or opted out, as the backup does.
  Keep it like a backup, and delete it when the rollback is done.

## What an import changes

`rollback-delta import` adds the rows that the target lacks. A row that the target
already has keeps its values, with these exceptions. The first two only fill an empty
time or move a time earlier:

- A stored milestone takes the message time, source and metadata of the file if id,
  key and `recorded_at` are the same. The milestones are the first, second and third
  message and the first voice visit.
- A `members` row takes the first message, third message and first voice visit from
  the events of the file that the target now holds. This completes a member who
  joined before the backup and wrote after it.
- A row of `steam_member_erasure_fences` or `music_member_erasure_fences` takes the
  later time, as in a restore.
- An opt-out of the target ends if the member opted in again on the live database, see
  [Members who opted in again](#members-who-opted-in-again).

A waiting late message names its `events` row only by the id, and in another
database that id can be another member's row. So the export adds a fingerprint of
the row (`waits_for_row`, a hash of its key and `recorded_at`), and the import adds
the message only if the target has that very row. If not, because the member was
removed there or the row is another one, it is reported as divergent and left out.
It also goes when the import removes its row.

A second import of the same file changes nothing, and the order of the lines does not
matter. After a part of a file, import the whole one, see
[Files that are cut off](#files-that-are-cut-off). Rows of members who were erased or
opted out can also go, see below.

Without `--apply` nothing is imported. The program only checks the file and prints how
many rows it has for each table. Exit 0 then means that the file is valid. With `--apply`
the exit code says what happened:

| Exit | Meaning |
|---|---|
| 0 | Everything in the file is now in the target, except the rows that are counted as left out. |
| 1 | Nothing was changed. The database is not reachable, refused a row, or the bot already ran on it and it is not clear what is newer (see [If the import is refused](#if-the-import-is-refused)). |
| 2 | Nothing was changed. The arguments or the file are wrong. |
| 3 | The import is done and stays. Some rows of the file were not taken, and the output names up to 50 of them. |

**Exit 3 is normal after a rollback.** The target keeps its own value of a row that
the backup already had, so at least the bot's saved position (`gateway_sessions`) and
`last_active_at` in `members` differ. Read the lines that start with `divergent`:

- `<table>:<key>` is a row that the target has with other values, and it keeps them. Do
  not set them by hand. The [comparison](#what-the-comparison-proves) names this row too.
- `privacy_opt_outs:<number> members are still opted out here, but not in this file`
  names up to 50 members. The bot stores no activity of them. See
  [Members who opted in again](#members-who-opted-in-again) for what to do.

`--acknowledge-divergent` only turns exit 3 into exit 0. It changes no row.

**Rows that are left out** have a number of their own, in total and for each table. They
belong to members who were erased or opted out in the target after the file was made, or
they are an opt-out that was taken back there. This does not change the exit code, and the
output does not say whose rows they are. Do not put them back.

### While an import runs

An import takes all of its tables before it reads anything, in the same order as an
opt-out, an erasure and the retention run, and `gateway_sessions` last. So nothing comes
between: what someone else stores is there before the import looks, or it waits until
the import is done. An opt-out or an erasure waits for at most 5 seconds. If the import
takes longer, it fails and stores nothing, and the member or the operator can repeat it.
A bot that saves its position waits too, so import before the bot starts.

### Members who were erased or opted out

The backup still has the rows of a member who was erased or opted out after it. An
export from before that has the member's later rows too. The import takes neither.

A removal deletes what it covers and stores a receipt, in one transaction. The receipt
of an opt-out is in `privacy_opt_out_audit`. An erasure by an operator has it in
`member_erasure_audit`, and one that the member asked for has it in
`retention_deletion_requests`. `steam_member_erasure_fences` tells whom an erasure was
for. Every export has all of these rows. For each member the import looks for the
receipt of the newest removal in the file:

- **The target has the receipt:** its rows of the member were stored after the
  removal, so nothing is deleted. That is also so when a row has an older time. A
  message can arrive long after it was sent, and its time is when it was sent.
- **The target lacks the receipt:** the backup is from before the removal, also when it
  was restored again after an earlier import. The import deletes the member's rows from
  the target, with the same rules as `erase-member` or the opt-out, and then adds what
  the live database had of the member. It prints how many rows it deleted. The removal
  keeps its time.
- **The target lacks the receipt, but has something from after the removal:** a row of
  the member with a later time that the file does not have, or a bot has run there
  since. Then some rows may be old and some new, and nothing tells them apart. The
  import changes nothing, names the members and ends with exit 1. See
  [If the import is refused](#if-the-import-is-refused).
- **The target has a newer removal than the file:** the file is too old for this
  member. The import leaves the member's rows out and counts them apart. It can also
  refuse the whole file, if a row belongs to a removed one.

An erasure keeps two kinds of rows and clears what they say of the member. The import does
the same:

- The draw of somebody else's giveaway stays for its other winners. In the draws that the
  backup has, zeros take the place of a winner who was erased. A file has no draws, see
  [Reconcile giveaway draws](#reconcile-giveaway-draws-before-starting-the-gateway).
- The two rows that lift a [temporary ban](privacy.md#what-is-stored) stay until it ends,
  without what staff wrote. This is also so if the member was erased in the target. The
  restore has set an open unban aside, so staff lift that ban in Discord. The import does not
  report this difference. If the ban has ended early on the live database, it does.

An import of an earlier version could store an opt-out without its receipt. If the live
database has such a one, the import takes the time of the opt-out for the receipt and
stores one with the actor `restore:rollback-delta`.

An open lobby card is not among the rows that an opt-out deletes, because the bot needs
its row to close the card in Discord. So the import adds an open card, also if the member
has opted out in the target. The bot then closes it and deletes the row.

A member who came back keeps the rows since then, also a message that was sent before
the removal and stored after it.

This needs the last export, so follow the [order of a rollback](#order-of-a-rollback).
What the import cannot see:

- **Only an old export.** If neither the file nor the target shows a removal, nobody
  can tell that there was one, and the member's old rows stay. That is so when the
  backup is restored again and only an export from before the removal is imported. Import
  the last export after it. If the live database is lost, keep the bot off. In the same way
  an old export can show an opt-in, although the member opted out again after it. So the
  import asks for the last export whenever it ends an opt-out.
- **A target that was restored again.** An opt-out that somebody asked for in the target
  is only there. If the backup is restored once more, that opt-out is gone. So store
  [requests during a rollback](#requests-during-a-rollback) on the live database.
- **An opt-out that was repeated with an older version.** An older bot and an older
  `privacy-opt-out` answer that the member is opted out already, and store nothing. If
  that bot has saved its position on the target, or has deleted the one from the backup
  for a new session, the import can be refused. If it was stopped before that, or if it was
  the older command, nothing shows the request. If the member had opted in again on the
  live database, **the import then ends the opt-out and does not refuse**. It only prints
  how many opt-outs ended. Repeat such a request with this version on the live database,
  before the last export.
- **Two versions.** Use the same version for the export and the import. An older export
  lacks receipts, or does not say who opted in again. An older import adds the receipt
  without deleting the rows, and a later import then takes them for new ones. An older
  import of a part of a file can add the receipt of an opt-out without the opt-out, and
  a later import then takes that for an opt-in. Restore the backup again after one.
- **Servers whose purge the live database has finished.** Their rows are back. After the
  import, `two-bot repeat-privacy` counts them as `servers to purge`, see
  [Restored databases](onboarding-operator-guide.md#restored-databases). A purge that is
  still queued there comes with the export.
- **Other rows that the live database deleted after the backup.** They are back, and
  nothing reports them. For example, a member who used `/privacy leaderboard-opt-in`
  after the backup is hidden on the leaderboards again until they repeat it.
- **Rows that somebody adds by hand** for a removed member before the import, with only
  times from before the removal. They go with the member's old rows.
- **A bot that ran on the target while the live bot was still running, or whose clock
  is far behind.** For an erased or opted-out member, the import compares the time of the
  last saved position on the target with the one from the live database. If the live one
  is later, it does not see that a bot has run on the target. A new row of the member
  still shows it. If the member has only a late message there, it goes with the old rows.
  So stop the live bot first.
- `music_member_erasure_fences` does not count as a removal, because leaving the server
  writes it too.

### Members who opted in again

A member can be opted out when the backup is made, and opt in again on the live database
after it. An opt-in deletes the opt-out and leaves no receipt. So each receipt of an
opt-out in the export says whether the member is still opted out. The import ends the
opt-out in the target if all of this is so:

- The file has a receipt for it and says that the member is not opted out any more.
- The file has every receipt of that member that the target has. A new opt-out has a
  receipt of its own, so an older file cannot end it.
- Nobody asked for the opt-out again in the target. Such a request gets no new receipt,
  because the member is opted out already. But the opt-out takes a time that is later than
  every receipt and every saved position in the target, whatever the clock says. This
  version does that with `/privacy opt-out` and with `privacy-opt-out --execute`. An
  opt-out with such a time stays, also if the live bot has gone on since, and also if the
  target was moved since with a backup and a restore. The import makes it later than what
  the file brought, so `two-bot repeat-privacy` keeps it too.
- That time is not the one in the backup file. Somebody can have asked again on the live
  database before the backup, and an opt-in after the backup is newer than that. The export
  takes the time from the file that `--backup` names. Without `--backup` the import keeps
  such an opt-out, names the member and ends with exit 3.
- No bot has saved its position on the target since the backup, and the position from the
  backup is still there. A bot of an older version does not store that somebody asked
  again. So after a bot ran, nobody can tell which choice is the newer one, and the import
  is refused as a whole. Without `--backup` it compares with the last position on the live
  database. It is then also refused if the backup had no saved position, for example because
  it is from before the first start of the bot. With `--backup` that is no problem.

It prints how many opt-outs ended. This holds for each server on its own. Everybody else
who is opted out in the target stays so, and the import leaves their rows out. If the
file does not show the opt-out, the import names the member and ends with exit 3. Either
somebody asked for the opt-out in the target, and then it has to stay. Or the
file is old, incomplete, from an older version or made without `--backup`. Then import the
last export of this version, or the member uses `/privacy opt-in` after the rollback.
Never delete the row by hand.

### Requests during a rollback

Stop the live bot first and keep it stopped. Then nobody can ask in Discord for anything
after the last export. If an opt-out is [approved](runbook.md#opt-out-requests) while no bot
runs, store it on the live database. Use the `privacy-opt-out` of this version, with
`TWO_DATABASE_URL` set to that database:

```sh
privacy-opt-out --guild "$GUILD" --member "$MEMBER" \
  --actor operator:owner-approved --execute --allow-live-guild
```

Run it also if the member is `opted out` there already. Then take the last export after it.
If you had already imported one, import the new one too. If you can only read the live
database, store the request right after a bot has started again.

Do not store the request on the restored database. The comparison would name it, and it is
gone if the backup is restored again. If it was stored there with this version, the import
keeps it, see [Members who opted in again](#members-who-opted-in-again).

### If the import is refused

The message starts with `nothing was imported` and names the members. It means that a
bot already ran on the target, or that somebody stored something there, before the last
export was imported. Stop that bot. Restore the backup into an empty database, and import
the last export before a bot starts there. What the bot stored in the refused database is
not in the new one, and neither is an opt-out that somebody asked for there. Store such an
opt-out on the live database before the export, see
[Requests during a rollback](#requests-during-a-rollback).

Do not go on with the refused database. The comparison names every row that the bot stored
there.

### Files that are cut off

A file can lose its last lines, for example because the disk was full, and nothing in it
shows that. So the line of a receipt also has the opt-out or the erasure fence that was
stored with it, and the newest receipt of the member. The line of an opt-out also has its
receipt. If a row itself is missing, the import takes it from there. The removal is then
complete, and nobody is in again because of the missing lines. If the row of an opt-out
was missing, the import names the member and ends with exit 3. In a file of an older
version the receipt does not say that. Then the member is opted out in the target and
named too, because they may have opted in again or not.

Import the whole file after it, before a bot starts. The target then has the same rows as
if the part had never been imported. Never start a bot after a part of a file: a removal
whose receipt was cut off is unknown there. If a bot did start, or a newer export comes
after the part, the import can be refused, see above.

If nothing is left of the file, the import takes no rows, says that the file is empty and
ends with exit 0. Then export again.

## What the backup file adds

The database stores when a transaction began, not when it ended. A transaction
that begins before the backup and ends after it is missing from the backup, and
its time is before `T_f`. No `T_f` finds it without a guess. The backup file has
the row id and the message time of each event that it holds, so the comparison is
exact, also for a backup that was taken while two bots were writing. The file
needs no new field, and old backups work too.

It also shows which opt-outs the backup had and since when, see
[Members who opted in again](#members-who-opted-in-again).

This covers `events`, `members` and the opt-outs. The other tables still count by time,
so for them the bot must be stopped during the backup, as [backup.md](backup.md) says for
a recovery dump.

## Order of a rollback

This is for an authorized cutover rollback to a backup. If the bot can run on the live
database or on a copy of all of it, [do that instead](#before-the-bot-starts-on-a-restored-database).
Then nothing is lost.

1. Stop every bot that writes to the live database, and start none there before step 6.
   This comes first, because an export has nothing that the live database gets later. Late
   messages that wait for their milestone come along with the export in step 3, and the
   bot on the restored database settles them. A bot from before #3507 ignores them.
2. Restore the backup file into the other database with `two-bot restore`. That
   database needs the full [role plan](database-roles.md), because an
   [erasure](privacy.md) refuses if the schema `public` and the bot's tables have
   different owners. A new PostgreSQL database gives `public` to `pg_database_owner`,
   and the plan changes that. A dry run of the erasure shows now if it would refuse. If a
   member asks for something before step 7, see
   [Requests during a rollback](#requests-during-a-rollback).
3. Export from the live database, with `--backup` and that same file. As `T_f`, use
   the time right before the backup began. The other tables count by it.
4. [Check the file and import it](#importing-an-export), with `TWO_DATABASE_URL` set to
   the restored database. This also repeats every erasure, opt-out and opt-in since the
   backup. If an older export was imported too, import the last one after it. An older one
   alone shows no later removal, and the member is back until then.
5. Read the exit code and the output, see
   [What an import changes](#what-an-import-changes). Exit 1 and exit 2 mean that
   nothing was imported, so do not go on.
6. Compare the two databases with `rollback-delta compare`, see
   [Before the bot starts on a restored database](#before-the-bot-starts-on-a-restored-database).
   Go on only after exit 0. After any other exit, start the bot on the live database again or
   on a copy of all of it. Expect exit 3 if the live database was in use since the backup.
7. Start the bot on the restored database, and only one bot. From here on, do not
   import. The same file again keeps what the bot has stored since, but it brings back
   rows that the bot has deleted since, for example a sign-up that was withdrawn. A file
   that was not imported before can be refused.

Do not run `erase-member` on the restored database for the members of step 4, neither
before nor after the import. It stores the current time, like an erasure that somebody
asks for after the rollback. It deletes what a member who came back has stored, and the
import then leaves that out. If it happened, start again with an empty database.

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
database available. If writes overlapped the replay (for example, a deletion
finished after the replay read the source, leaving an erased member in a draw):

1. Freeze both databases. Run `repeat-privacy` and the authorized erasures again
   **before** importing receipts, until a run finds nothing. Then reconcile
   every round.
2. If receipts were already imported, keep the evidence and start again from a
   clean copy made before the import.
3. If evidence is missing, stay offline.

A draw can change long after its original announcement.
The export omits **all** draws, including new rounds. Import rejects older
files that contain draws. Regenerate the export with the current tool.

1. A draw can name a member whose entry is gone if it committed after erasure. Look
   for that in the source, before you copy or export it. Check both winner IDs and
   replaced winners against authorized requests. Run `erase-member` on the source for
   any remaining erased member.
2. For a copy of the source, follow
   [Restored databases](onboarding-operator-guide.md#restored-databases). For a backup
   with an import, follow the [order of a rollback](#order-of-a-rollback). That import
   repeats every erasure since the backup, also in the draws that the backup has.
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
`crates/cutover/tests/rollback_delta_members.rs` restores members with their
events and runs the report with 150,000 of them.
`crates/cutover/tests/rollback_erased_members.rs` erases and opts out members between
two exports, lets them opt in again and imports the files in every order, cut at every
line, and after somebody asked for an opt-out again.
`crates/cutover/tests/rollback_delta_db.rs` seeds rows before and after `T_f`
across `events`, `members`, `member_levels`, `tickets`, and
`guild_settings`, asserts exact counts, unmeasurable/missing reporting, the
25006 read-only proof, the export row total, and the usage-error exits:

```sh
python3 scripts/cargo_cache.py run -- test -p two-bot-cutover --test rollback_delta_db
```
