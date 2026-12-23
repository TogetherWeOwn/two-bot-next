# Can database storage grow 100 times slower? (#3467)

**Missed.** A prototype that packs old days makes the database grow 38 to 41 times slower, not 100. It is not wired
into the bot.

| Bytes added per Discord event | Today | Packed | Times slower |
| --- | ---: | ---: | ---: |
| Same 40,000 events, nothing expired yet | 1,667 to 1,680 | 40.8 to 43.8 | 38 to 41 |
| After the bot's retention, policy v12 | 1,442 to 1,450 | 40.1 to 43.4 | 33 to 36 |
| After the bot's retention, older policy | 841 to 846 | 37.3 to 39.9 | 21 to 23 |
| Plain `VACUUM` every night | 1,989 | 139.5 | 14 |
| Plain `VACUUM`, two tables reindexed every 8th night | 1,989 | 42.0 | 47 |
| Ceiling, breaks website reads, not a result | 1,667 to 1,680 | 15.8 to 16.8 | 99 to 106 |

Ranges are three made-up servers. The two plain `VACUUM` rows are one server. Measured at 8110ad0bb with PostgreSQL
18.6.

## Why not 100

100 times slower leaves 16.8 bytes per event. On the first server the packed copy used 42.8:

| Part | Bytes per event |
| --- | ---: |
| Packed blocks | 11.1 |
| Live member state (`members`, levels, cooldowns) | 5.1 |
| One row per join, rules acceptance, onboarding step and leave | 26.6 |

Blocks and live state leave 0.6 bytes per event for those last rows. There are 2,035 of them, and a Postgres row costs
28 bytes before it holds any data, so even empty rows would take 1.4. They have to stay rows because the website's
views read joins and leaves with SQL, and the bot looks the others up by keys that can come back.

The ceiling row packs them anyway. It lands on both sides of 100, so this event mix leaves no margin even then.

## What the rows mean

- **Same batch**: a server with 48,000 events minus the same server after its first 8,000, both after `VACUUM FULL`.
  Every table and index in the database counts, and so do the packed blocks. Nothing moves outside the database.
- **After retention**: the bot's own retention job ran on both copies. The older policy deletes `event_store` and voice
  rows after 30 days, before they would be packed, so packing has less to save.
- **Plain `VACUUM`**: rows arrive day by day and freed space is reused but not returned, as on a live server. Each row
  that stays keeps its whole index page alive. Rebuilding the indexes of `community_facts` and `events` with
  `REINDEX CONCURRENTLY` frees those pages.
- **Fixed cost**: every database also stores one primer of about 50 kB. It is not growth, so it is not in the table.

## How it works

Six tables repeat each event: `event_store`, `community_facts`, `operational_audit_log`, `events`, `xp_awards` and
`rollback_journal`. One message ID is stored six times, counting keys and indexes. When a server's days are older than
any live reader needs, `packed_history` holds them instead, ten days to a block.

A block stores each value once and learns where the copies come from. An adaptive range coder writes the rest. The
packer unpacks each new block and compares every row with the original before it deletes anything.

The bot's own code still does all expiry and deletion. The rows it must see go back into their tables first.

## What was checked

`tests/live_code.rs` runs the bot's own functions on two copies of one server, one of them packed.

| Check | Result |
| --- | --- |
| Unpack, and pack again after a partial unpack | every row of every table identical |
| Rollups for 30 days, home stats, 4 weekly scorecards, Steam rollup, milestones, memberships, 3 website views | same answers |
| Read an old message by ID | same row |
| Retention under the older policy and v12 | same number deleted, same rows left |
| Opt-out, then erasure, for two members | same rows left, and no block names them |
| Purge of a removed server | same rows left, no block left |
| `up.sql` and `down.sql` | same schema and rows. `down.sql` refuses while a block holds history |

With expiry or member lookup broken on purpose, the matching check fails. Two rules came from looking for differences:

- One voice row a day stays in `events`. Otherwise `funnel_daily` drops days that only had voice.
- `rollback_journal` rows are unpacked before a server purge. Today they outlive it.

## Limits

- These readers have no time limit and would have to unpack first: the voice reconcile report without `since`, a
  rollback that starts before the packed days, and the author lookup when someone edits or deletes an old message.
- On a very quiet server the ops page's newest 51 audit entries could come up short.
- The scorecard's duplicate probe reads all of `community_facts` and would not see packed rows.
- `member_erasure` finds uncovered member data by column name. It would not notice members inside `body`.
- Packing, erasure and retention need a shared lock. The checks run them one after another.
- Before retention the prototype unpacks everything older than 30 days. Under v12 that is far more than retention
  deletes, so a real version should use each table's own limit.
- CPU time and WAL were not measured.
- `clock.sql` models the columns that the server clock fills. The event mix is the one in `pipeline_capture_bench`.
  More joins per message make the ratio worse.

## What a real version waits for

It would change `retention.rs`, `member_erasure_plan.json`, `database_roles.rs`, `backup/dump_file.rs` and
`migrations.lock`. #3451, #3482, #3486 and #3489 change those files now.

## Repeat it

```
./run.sh          # everything, about 45 minutes
./run.sh checks   # only the checks
./run.sh growth   # only the sizes
```

It needs Rust and PostgreSQL 18, starts its own database server in `work/`, and removes it afterwards.

`results/` holds the output behind the first table: `summary.txt`, `growth.tsv` per table and server, `steady.tsv` per
day, and `bits.tsv` with what each packed column costs. The servers use seeds 1, 3 and 4. The primer uses seed 2 and
the checks use seed 5, so nothing is measured on data the packer has seen.
