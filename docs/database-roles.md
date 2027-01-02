# Database roles

The bot, migrations and web reader must not share an owner credential. These
roles are PostgreSQL `NOLOGIN` privilege groups; this tooling never creates,
prints or rotates passwords. The operator provisions separate login identities
and grants each exactly one group. The one exception is the
[staging check's send lane login](runbook.md#staging-check-for-servers-the-bot-left), which belongs to no group and
may use `discord_send_admission` only. Never grant the migrator group to a runtime,
reader or read-only login. Groups must have no outgoing memberships (including
predefined roles such as `pg_read_all_data`) or superuser/CREATEDB/CREATEROLE/
REPLICATION/BYPASSRLS attributes. The read-only migrator group owns nothing and
holds no membership path into the migrator group.

| Group | Database | Bot schema | Bot tables | Sequences | `web_v1` |
| --- | --- | --- | --- | --- | --- |
| `two_bot_migrator` | CONNECT, CREATE; no TEMP | Owner (DDL) | Owner | Owner | Owner |
| `two_bot_runtime` | CONNECT; no CREATE/TEMP | USAGE, no CREATE | Ordinary tables: SELECT, INSERT, UPDATE, DELETE; admission lanes: SELECT, INSERT, UPDATE only | USAGE, SELECT; no UPDATE | No access |
| `two_web_reader` | CONNECT; no CREATE/TEMP | No access | No access | No access | USAGE; SELECT on the reviewed views |
| `two_bot_migrator_ro` | CONNECT; no CREATE/TEMP | USAGE, no CREATE | SELECT on ordinary tables, admission lanes and SQLx ledger; no DML, no access to `runtime_only` tables | No access | USAGE; no view or function access |

The owner-grant journal (`voice_owner_grants`) is an ordinary `table`-kind
entry under this policy: the runtime group holds SELECT, INSERT, UPDATE and
DELETE on it, the migrator owns it, the read-only migrator group holds SELECT
only, and the web reader has no access.

No runtime, reader or read-only migrator grants carry grant options. Runtime cannot create schemas,
tables, temporary tables or functions, alter tables, truncate them, or read the
SQLx migration ledger. The `two_bot_migrator_ro` group exists for the
read-only migration-plan step and the
[pending deletion counts](runbook.md#pending-deletion-counts): it reads bot tables, the admission lanes and the
ledger through SELECT only, with no DML, DDL, sequence, function or default
privileges, so a plan run can never change data or schema. Migrator-only tables
stay unreadable to it, exactly as for runtime and reader.

Existing append-only audit triggers continue to constrain DML after a grant.
Restricted admission tables
(`discord_send_admission`, `voice_create_reservations`,
`live_sequence_watermarks` and `event_social_deliveries`) grant runtime
SELECT, INSERT and UPDATE only, with DELETE and TRUNCATE denied.
Normal room operations preserve accepted create history across rollback and
restart. The privacy erasure operation leaves unsettled reservations intact.
Reader and PUBLIC receive no admission-lane access.
The verifier requires these three runtime privileges,
read-only SELECT for the migrator-plan role, and rejects extra erase or public access.
Standalone member erasure uses the migrator-only audit table. Scheduled
retention erases settled reservations through the empty
`voice_create_reservation_deletions` relation. Its INSERT rule runs the
settled-only DELETE as the relation owner, preserving the runtime's direct
admission grants. The legacy `backfill_history_messages` statement trigger
refuses non-owner writes, while preserving the ACL and owner recovery path.

`voice_heat_hours` is a migrator-owned `retained_aggregate`. The role plan
lets runtime select, insert and delete hourly rows for immutable flushes and
expiry. It grants no runtime UPDATE, TRUNCATE or grant option. Restore can
clear the table; the website reader, read-only migrator and PUBLIC cannot
access it. These grants do not register a collector, install a heat view or
change the web contract version.

`member_leaderboard_opt_outs` is a `legacy_view` over the Discord rows of
`leaderboard_hides` for bot releases before migration 0511. Runtime may select, insert
and delete through it, and the view itself refuses every read but the older
`/privacy` statements. It is in `public`, so the website reader has no access. A later
migration may drop it once no such release can come back.

`retention_alerts` and `retention_purge_checks` are `runtime_only`. The runtime has the
same rights as on an ordinary table. Migration 0513 grants them itself, so the bot can use both
tables before the plan is applied again. The read-only migrator group has none, because no
plan, pending deletion count or staging check reads them, and `removal_id` links a check
to the server in the purge queue. It still reads that queue and the deletion requests.
`two-bot repeat-privacy --execute` can read `retention_purge_checks` in the previous database
when replacing an earlier queued purge, so that command needs its own reviewed read-only login
rather than `two_bot_migrator_ro` (see
[Restored databases](onboarding-operator-guide.md#restored-databases)).
After a change of kind, apply the plan again: it takes the old grant away. `verify` finds
a grant that reaches the group directly, through PUBLIC, for one column or through a
membership. It cannot see a grant to a login. `sql/verify_read_only_login.sql` can.

Two other migrator-only tables, `member_erasure_audit` (operator
accountability) and `invite_campaigns` (go.two.gg redirect store), have
readers outside the service roles: `two-bot backup` reads
both through `DUMP_TABLES` (`crates/core/src/backup/dump_file.rs`, via
`dump.rs`; a runtime-group login cannot read them, so the nightly dump would
abort), `two-bot repeat-privacy` reads `member_erasure_audit` in both databases
(so `two_bot_migrator_ro` alone cannot run it), `rollback-delta compare` reads
all tables and sequences in `public`, and the go.two.gg `REDIRECT_DB` connector
reads `invite_campaigns`
(`wrangler/src/redirect-store.ts`, unbound today with a snapshot fallback).
Each of those readers needs its own reviewed identity. The reviewed backup
identity needs `SELECT` on `music_favorites_id_seq` and `music_playlists_id_seq`
from v22 and on `rollback_journal_id_seq` from v23. It needs no read access to
the three tables. It also needs `SELECT` on the SQLx ledger (`_sqlx_migrations`) when it
exists, because the dump records the applied cutover migrations in the
manifest (see `docs/backup.md`); no group here gains that grant for backup —
runtime stays unable to read the ledger. A login that also runs the live query of
`scripts/rollback_readiness_probe.py` needs `SELECT` on `gateway_onboarding_jobs_id_seq` too.
The backup itself does not need that grant. The plan transfers both
tables to the migrator and grants the migrator ALL with no runtime or reader
grant; the verifier requires migrator ownership/privileges and rejects any
runtime/reader access, including TOAST-storage ownership drift.

The three opt-out tables (`privacy_opt_outs`, `guild_analytics_settings`,
`privacy_opt_out_audit`, plus the audit `id` sequence) are ordinary `table`
kind instead: the always-on runtime reads suppression and switches on its
hot write paths, and operator opt-outs execute through the app pool, so the
runtime needs SELECT/INSERT/UPDATE/DELETE there. See `docs/privacy.md` for
what those rows mean.

The game-activity aggregates table (`game_activity_guild_aggregates`) is
ordinary `table` kind for the same reason: the hourly voice-boot flush loop
upserts per-(guild, game) counters through the app pool, and the operator
trend report reads them back through it. The table carries no member column,
so there is nothing to erase and no reader grant beyond the app pool.

The assistant monthly-cap ledger (`assistant_monthly_builds`) is ordinary
`table` kind for the same reason: the template-assistant send path upserts
the per-guild (`month_key`, `build_count`) row through the app pool under a
row lock, and the V12a cap check reads it back through it. The table carries
no member column, so there is nothing to erase and no reader grant beyond
the app pool.

The scheduled-event epoch-claim table (`scheduled_events_claim`) is ordinary
`table` kind for the same reason: `replace_events` conditionally upserts the
per-guild epoch row through the app pool inside its snapshot-swap
transaction. The table carries no member column, so there is nothing to
erase and no reader grant beyond the app pool.

The scheduled-event delete-tombstone table (`scheduled_events_tombstone`) is
ordinary `table` kind for the same reason: `replace_events` writes one row
per DELETE-removed id through the app pool inside its snapshot-swap
transaction, and reads the guild high-water back through it before touching
the mirror. The table carries no member column, so there is nothing to
erase and no reader grant beyond the app pool.

The event voice pair (`event_voice_channels`, `event_voice_presence`) is
ordinary `table` kind for the same reason: the claim path, the presence
transition hook and the reconcile passes read and write both tables through
the app pool. The presence spans carry a member column (`user_id`, erased
via the scheduled-event mirror); the channel row carries no member identity.

The admin API token registry (`admin_api_tokens`) is ordinary `table` kind
for the same reason: the container authorizer reads the token row through
the app pool when the later transport slices land (slice 0 ships the table
with no reader yet). Secrets are hash-only; `issued_by` is operator
attribution retained by the erasure allowlist. The table carries no member
column, so there is nothing to erase and no reader grant beyond the app
pool.

The giveaway tables (`giveaways`, `giveaway_entries`, `giveaway_draws`) are
ordinary `table` kind for the same reason: the giveaway store creates,
enters, leases and draws through the app pool. Unlike the tables above they
do carry member columns (`created_by`, `user_id`, `winner_ids`, and the
`single:<id>` replaced-winner id inside `reroll_kind`), so member erasure
and guild purge cover all three tables in the reviewed erasure plan; there
is no reader grant beyond the app pool.

The event instance window table (`event_instance_windows`) is ordinary `table`
kind for the same reason: the transactional event-observation writers and the
voice lookup read and write it through the app pool. It holds non-member
durable lifecycle, order and revocation evidence keyed by guild, event and
instance start, with no member column, so there is nothing to erase and no
reader grant beyond the app pool. Backups archive it (v16); an old-format
restore clears it and never backfills liveness.

The dormant attendance tables and session ID sequence use the reviewed grants,
with no web reader access. Member erasure removes scoped sessions; guild purge
removes both tables' rows for the guild.

The reader cannot read bot base tables, including through inherited/public or
column-level grants. Normal PostgreSQL views deliberately run with their owner's
base-table privileges: only the reviewed `web_v1` projection is exposed. Do not
use `security_invoker` views for this owner-mediated contract. The reader also
needs EXECUTE on exactly `_ts(text)`, `_iso(timestamptz)` and `_json(text)` in
`web_v1`, the invoker-rights formatting/parsing helpers used by those views. No
other application function may be executable by the runtime or reader. Trigger
functions do not need runtime EXECUTE once their triggers have been created.

## Channel lane reconciliation access

The local operator-only `two-bot moderation release-channel` command uses existing
grants; it never migrates or creates roles. Use an already approved,
environment-bound operator login, not a runtime-owned credential recovered from a
process. `--operator` is attribution; the audit additionally records the actual
PostgreSQL login and effective role. No public/slash/website release route exists.

| Table | Inspection | Explicit confirmed release | Existing group |
| --- | --- | --- | --- |
| `moderation_channel_executions` | SELECT | SELECT, DELETE | `two_bot_runtime` DML; `two_bot_migrator_ro` inspection only |
| `moderation_idempotency` | SELECT | SELECT, UPDATE | `two_bot_runtime` DML; `two_bot_migrator_ro` inspection only |
| `moderation_audit` | None | INSERT (strict, same transaction) | `two_bot_runtime` DML |
| `moderation_lockdowns` | Reconciliation reads outside the CLI | **No access/write by this command** | Existing recovery policy unchanged |

The ledger is retained as a terminal replay tombstone, not deleted, and the
member-erasure plan skips it (`done` / `operator_released`), so the personal audit
rows can be erased without re-arming the old key. The caller-supplied key may
itself be a member snowflake; if so, it remains as an identity-bearing replay
fence because changing it could let delayed delivery repeat the uncertain
mutation. The linked audit row, including matching keys and free-text reasons,
remains covered by the erasure manifest. Release replaces the obsolete ownership
token and actor-derived request hash with fixed `operator_released` markers; the
original token and hash are redacted from inspection and audit snapshots. A
read-only login cannot confirm release; `two_web_reader` cannot inspect or
release these base tables. No new privilege is required. Follow the
[channel reconciliation checklist](channel-lane-reconciliation.md) before any
confirmation; a database grant is not incident approval.

## Plan and verify

```sh
two-bot db roles plan > database-roles.sql
two-bot db roles plan --phase bootstrap > database-roles-bootstrap.sql
# Review the rendered SQL; operator applies it separately.
two-bot db roles verify
```

Both phases snapshot whether `current_user` already had a direct
`two_bot_migrator` membership before any group is created. If the identity
already has usable SET/USAGE, the plan leaves that membership and its grantor,
ADMIN, INHERIT and SET options untouched. If a temporary membership is needed,
it is granted explicitly as `CURRENT_USER` (`WITH INHERIT TRUE, SET TRUE` on
PostgreSQL 16+, plain `GRANT` on 15) and only that grant is revoked before
`COMMIT`; the plan refuses when the membership is still unusable. Without it a
non-superuser provisioning identity fails at `ALTER SCHEMA public OWNER TO
two_bot_migrator` and loses `public` access once ownership flips. If the
identity's own unusable grant (granted by itself) would need its options changed
for the plan to proceed, the plan refuses without changing the membership.
PostgreSQL 16+ automatically gives a CREATEROLE creator an ADMIN-only membership
on a newly created role; that membership is distinct from the plan's temporary
grant and is preserved. When the identity held no direct membership before the
plan, the plan also revokes any membership granted by the identity itself at
the end, which covers the usable self-grant that `CREATE ROLE` adds when the
identity's `createrole_self_grant` setting is non-empty (PostgreSQL 16+); that
row is never one the operator put there. Memberships the same setting adds in
the runtime, web reader and read-only migrator groups are outside this rule and
are not touched. Bootstrap skips absent relations and the two privacy
trigger functions before their migrations. Neither phase contains passwords
or login grants.

`plan` prints SQL without opening a connection, reading a database URL or executing
anything. There is deliberately **no apply subcommand or --apply flag**. This is
stricter than requiring an explicit non-test apply flag. `sql/database_roles.sql`
and `sql/verify_database_roles.sql` are templates: the CLI embeds the common
`sql/database_role_matrix.sql` object allowlist. Do not apply the unrendered plan.

`verify` uses `TWO_DATABASE_URL`, skips migrations, and inspects catalogs inside a
read-only transaction with a catalog-first search path. Exit 0 means no group
matrix drift; exit 1 means drift or inspection/connection failure; malformed CLI
arguments exit 2. Connection errors with potentially sensitive details are
withheld. Findings identify objects/privileges, never table contents or passwords.
Drift is a failure, not an automatic repair.

The tooling requires **PostgreSQL 15 or newer**, including parameter ACLs and
view `security_invoker` options; an unsupported catalog/query fails verification,
never returns PASS. Verification checks missing groups/objects, group attributes
and memberships, database/schema privileges, ownership/object kinds, effective
table/column/sequence/function privileges (including PUBLIC), grant options, parsed
boolean view invoker settings and unsafe future grants. Explicit grants cover the
reviewed matrix's ordinary bot tables, restricted admission lanes, migration
ledgers, migrator-only tables, sequences, web views and functions (trigger helpers
and `web_v1` helpers). The read-only migrator group additionally reads the ordinary tables,
the admission lanes and the ledger; it reads no migrator-only or `runtime_only` table,
sequence, view or function. This includes
`gateway_onboarding_jobs` and its sequence: the DML-only gateway must recover and
write this queue, while the web reader must not access it. A detached SERIAL
sequence remains required even after `OWNED BY NONE`. New relations/sequences need
a reviewed matrix update; there are **no wildcard future-table grants**.

Migrator-created functions default to no PUBLIC EXECUTE. Ownership alone does not
prove ordinary ACL privileges: verification checks the migrator's required table,
sequence and helper-function rights, and reapplication restores those rights.

No group may hold explicit parameter SET/ALTER SYSTEM grants, including grants
through PUBLIC or with grant options. Such grants (e.g. `session_replication_role`)
can disable audit triggers without a superuser attribute. They are cluster-wide:
the plan does not revoke them automatically; any correction needs an independently
reviewed operator change.

Functions in a schema a group cannot use (no USAGE) are not callable by it and are
not drift. Managed Postgres installs extension helpers this way: PlanetScale puts
`hypopg` in its own `pscale_extensions` schema with default PUBLIC EXECUTE and no
USAGE for other roles. A USAGE grant on such a schema makes its functions count again.

Normal PUBLIC catalog reads/functions remain available. No group may own a
system-schema relation, function or schema (ownership grants implicit DDL and
grant authority even when EXECUTE already belongs to PUBLIC), except the migrator's
automatically transferred TOAST storage/indexes of allowlisted bot tables. Additional system-schema
relation, column, function and schema grants are checked against PostgreSQL's
`pg_init_privs` initial PUBLIC ACLs (or its default ACL where no initial ACL exists),
not the possibly drifted current PUBLIC grants. Built-in `information_schema`
objects have no initial ACL records: the policy allows SELECT and schema USAGE
only on its shipped objects (OID below `FirstNormalObjectId`, 16384); user-added
objects do not inherit that exception. Sensitive catalogs such as `pg_authid` and
restricted catalog functions do not gain an exception. Tests check grants without
reading password-verifier values or server files.

A group-only PASS does **not** certify independently provisioned login identities,
other databases in the PostgreSQL cluster, RLS policy behavior, arbitrary changed
view/function definitions, or the contents of the website projection. These
remain deployment/review responsibilities. Audit actual login bindings for
superuser/bypass attributes, direct grants, database ownership, and additional
memberships; do not rely on group verification alone. That audit covers every
login, the bot's included: the bot's own check (below) proves only that its
login has the runtime access and is not a table owner or privileged role.

### Runtime login check

The gateway's `DATABASE_URL` login is a Worker secret, so no workflow or
operator tool can connect as it. The bot checks it instead: every `/readyz`
carries `database_access`, the result of `sql/verify_runtime_login.sql` run as
that login in a read-only transaction. It passes only when the login inherits
`two_bot_runtime`, is not a migrator member, owner of a matrix table or
privileged role, and holds the runtime privileges on every table in the serving
build's matrix. So a grant to the runtime group reaches it. It checks minimum
access only: extra direct grants and database or schema ownership are left to
the operator's audit above. The field never gates readiness. The check opens
its own connection, never one from the pool, and runs one at a time: a probe
that arrives while a check runs reports `unavailable`, so a slow check cannot
take connections from readiness or member work.
`/readyz` is public, so it shows only the verdict, a finding count and
`target`: the first 16 hex digits of SHA-256 of the host, port, database and
branch the bot is connected to, one per line. The host and port come from the
bot's connection, lowercased; the database is the one the server reports; the
branch is the login's suffix after its last dot, which is how PlanetScale picks
a branch (empty without a dot). Findings go to the container log as
`msg=runtime_database_access` when they change.

Read it from any machine, with no credential:

```bash
curl -s "$WORKER_URL/readyz" |
  python3 scripts/runtime_database_access.py --expected-sha "$SHA" \
    --expected-host "$HOST" --expected-database "$DATABASE" --expected-branch-id "$BRANCH_ID"
```

Pin the same target the migrate gate pins. Staging: `STAGING_WORKER_URL`, the
preview head, and the `staging_host`, `staging_database` and `staging_branch_id`
of that preview's staging-migrate run. Production: `PRODUCTION_WORKER_URL`, the
full SHA of the latest successful `deploy-production.yml` run (not the head of
`main`, which can be ahead of what serves), and the `TWO_BOT_PRODUCTION_HOST`,
`TWO_BOT_PRODUCTION_DATABASE` and `TWO_BOT_PRODUCTION_BRANCH_ID` variables.
The port defaults to 5432, the direct port the gate requires. Exit 0 is a pass.
Exit 1 says what failed without echoing the body. A wrong `target` means the
bot is connected somewhere else: another host, port, database or branch, even
one with the same database name. Missing pins never pass: no host or database,
or a PlanetScale host without a branch id, is a usage error (exit 2).

For a migration that grants the runtime group a new table:

1. Before merging, read the check on the serving build. A pass proves the
   login inherits the group the migration grants to. Stop on anything else.
   `unavailable` is inconclusive: read it again. A fail is a missed grant only
   when the log shows `runtime group missing`, `login is not a runtime group
   member` or `login does not inherit the runtime group`; fix any other finding
   before merging too.
2. After the deploy, confirm the migration applied: `migrate_apply` succeeded
   for the versions in the `production-migrate-plan` manifest's
   `pending_before` (staging: the `staging-migrate.yml` apply run). Have the
   operator run `two-bot db roles verify` for group drift (0 findings). Read
   the check again on the new SHA. The new build's matrix names the new table,
   so a pass proves the bot's own login can use it. Before the table exists
   the check fails with `missing relation`.
3. If it fails after the deploy, keep the migration: never drop the table,
   edit the migration ledger or change a request time. Have the operator
   grant the missing privilege through the reviewed role plan, then read the
   check again. Do not restore a build that predates the migration. A build
   whose member erasure plan does not cover a new table's member column holds
   every member erasure and guild purge as a schema gap, with grants or
   without them. From 0509 on, that is every build without choice-aware
   deletion support (see [privacy.md](privacy.md)).

Reverting the check itself is an ordinary revert: no schema, binding or secret.
It removes only `database_access` and keeps every other change, so it is never
a rollback of an application change that a migration needs.

## Operator boundary and deployment order

Applying roles to Neon is outside agent execution and automated tests. Use an
authorized operator identity capable of creating groups, changing object owners
and revoking grants; do not copy a credential from another service if it fails.
The plan is transactional and refuses unsafe existing groups instead of changing
their login status or silently removing memberships. It contains no passwords.

1. For the first bootstrap, the order is fixed: (a) the authorized
   provisioning identity applies the rendered bootstrap phase
   (`two-bot db roles plan --phase bootstrap`), which transfers the existing
   allowlisted objects and skips relations/sequences the pending migrations
   have not created yet; (b) the operator provisions the dedicated migrator
   login as a member of `two_bot_migrator`; (c) the migration runner plans the
   pending set read-only for review; (d) the runner applies the pending
   migrations with `SET ROLE two_bot_migrator`, so new objects are
   migrator-owned from creation; (e) the provisioning identity applies the
   full phase (`two-bot db roles plan`, the default), idempotently; (f) verify
   reads 0 findings. For later migrations, the order is fixed: (a) review the
   plan — `staging-migrate.yml --target staging`, dispatched by hand, for
   staging; for PlanetScale main `two_bot`, the read-only `migrate_plan` job
   that `deploy-production.yml` runs automatically before every deploy that
   touches a migration, passing `production_branch_id` (required for
   `*.psdb.cloud` hosts; it must match the binding username's
   `{role}.{branch_id}` suffix) — and review the pending set; (b) let apply
   run: staging dispatches apply through the reviewed environment, production
   runs the same workflow's `migrate_apply` job with no separate approval,
   so the dedicated
   migrator login creates objects with `SET ROLE two_bot_migrator` from the
   start: creator-specific default ACLs belong to the group, not automatically
   to a member login; (c) the provisioning identity reapplies the reviewed full
   plan after migrations and view updates, then `verify` reads 0 findings.
   Install schema-matched views and helpers before bootstrap (1.0 on pre-heat
   targets); functions stay strict in both phases. Apply `sql/web_v1.sql` after
   migrations and before the full role plan with `public` as the bot-table search
   path. See the [heat reader fallback](bot-site-contract.md#5-voice-heat-map--the-now-lines-measured-truth).
2. Review and apply the rendered role plan with the authorized provisioning
   identity. It transfers only allowlisted objects to `two_bot_migrator`; unrelated
   tables are not transferred or granted to the runtime.
3. Verify group drift and independently verify the four login bindings. Point
   gateway `DATABASE_URL` at the runtime login, website at the reader login,
   and the read-only plan step at a login holding only `two_bot_migrator_ro`.
4. Start the gateway **after** migrations. Gateway connections now explicitly
   skip migrations: a DML-only credential must never be used for startup DDL.

**Shared-database impact:** the plan removes database CONNECT/TEMP and schema
USAGE/CREATE grants from PUBLIC, and transfers `public`/`web_v1` schema ownership.
Before applying, explicitly grant unrelated services their intended access and
review schema ownership with the operator. Do not apply blind to a shared Neon
database. The verifier reports unexpected access in other user schemas rather
than silently revoking another application's privileges. Existing column grants,
creator-specific schema default grants, or unrelated PUBLIC function grants may
also require a separately reviewed operator correction.

Rollback is an operator-reviewed restoration of the prior ownership/ACL inventory
and login configuration, not dropping groups or deleting data. Save that inventory
before changing permissions. Never rotate/delete a credential as a side effect.

For a separately authorized staging recovery to a pre-0482 build, restore
the prior ACL by revoking the runtime and read-only migrator grants on
`public.live_sequence_watermarks`. Preserve the table and verify roles with
the recovery SHA before dispatching. The forward role plan restores the grants.

### Voice heat staging backout

For separately authorized staging recovery to a pre-heat build with
`voice_heat_hours`, confirm the target and stop 1.1 installs and role applies.
As the object owner, run the [atomic backout](../sql/voice_heat_staging_backout.sql);
it restores 1.0 and revokes the grant without touching samples. Dispatch only
if `two-bot db roles verify` at the recovery SHA is clean. To roll forward,
reinstall 1.1, reapply the full role plan, and verify at the new SHA.

## Testing

Database tests use only disposable `agent-testdb` / the existing CI PostgreSQL
service and share the strict guard extracted from `internal_action_store`: explicit
empty-password `agent_test`, host `agent-testdb`, port 5432, database `agent_test`,
no URL overrides or inherited nonempty password. The test then creates a generated
scratch database and unique cluster roles; it removes only those generated names.
No production, staging or existing application database is touched.

```sh
# Controller: compiling tests always use the bounded Cargo wrapper.
TWO_ROLES_TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/agent_test \
  python3 scripts/cargo_cache.py run -- test -p two-bot-core --features db \
  --test database_roles
```

Hosted CI automatically runs the acceptance test on its ephemeral service during
the existing integration-test step (`GITHUB_ACTIONS=true` selects the fixed test
URL). Without CI or `TWO_ROLES_TEST_DATABASE_URL`, the offline suite makes no
connection; configured failures are never skipped. Tests apply every real migration
in version order (directory enumeration, not a hardcoded subset) and the actual
view contract, apply the plan twice, exercise allowed DML/DDL/view reads and
denied runtime CREATE/ALTER/TRUNCATE/temporary-table and reader base-table
operations, then inject and restore privilege drift. Ticket and transcript tests
exercise valid runtime CRUD, deny reader SELECT/INSERT and runtime ALTER/TRUNCATE,
and detect missing runtime and excess reader privileges on both tables, restoring
a clean matrix after each drift. The B2 regression exercises runtime CRUD on the
six runtime tables and migrator-only denial on the two `migrator` tables, with
drift cases for both classes. Offline tests also cover CLI execution-flag
rejection and directory-enumerating matrix coverage over every migration file.
