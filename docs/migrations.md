# Migration numbering and checksum guard

`python3 scripts/check-migrations.py` checks all files under
`crates/*/migrations`, including new crates such as `crates/store`. Files must be
flat, regular (not symlinked) SQL files named `NNNN_name.sql`; names use lowercase
ASCII letters, digits and underscores, starting with a letter. Numbers are
unique across the entire workspace and remain in the bot allocation **0001–0999**.
The shared database's web allocation **1000–1999** is not available to this bot
(see [parity §5](parity.md#5-db-tables--queries)). Gaps are allowed; this guard does not
renumber any migration or execute SQL.

## Lock format and adding a migration

The root `migrations.lock` is JSON with version `1` and a `migrations` object keyed
by repository-relative filename. Every migration has exactly one entry:

```json
{
  "version": 1,
  "migrations": {
    "crates/cutover/migrations/0001_example.sql": {
      "sha256": "<64 lowercase hex characters>",
      "justification": "Add example table; explain the change and reference its work item."
    }
  }
}
```

1. Pick an unused bot number across **all** crates, not just the target directory.
2. Add the SQL and its lock entry together. Compute SHA-256 over the exact file
   bytes, e.g. `sha256sum crates/cutover/migrations/NNNN_name.sql`.
3. Write a nonempty, one-line `justification` explaining why the migration exists.
4. Run both checks below and include the SQL/lock changes in the same PR.
   `make staged-migrations` checks the lock against the staged files, without the baseline.

An unlisted new migration fails, as does a stale lock entry, invalid/duplicate
JSON key, malformed filename, duplicate number or checksum mismatch. Byte changes
include comments and line endings. All 18 existing migrations are initially
locked without changing their contents; this is a source-control baseline, **not
an attestation that a database has applied them**. CI never queries migration
history in staging or production.

<a id="risky-statement-lint-required-with-one-advisory-rule"></a>
## SQL migration lint

`scripts/check-migrations.py` runs `scripts/lint_migrations.py` on every new or
changed migration and every changed non-migration contract SQL file. The same
check runs at commit through `make staged-migrations` (invoked by
`.githooks/pre-commit`) and in CI (`migration-safety`, with `--base-ref`).

It combines pinned `squawk` 2.69.0 (configured in `.squawk.toml` with
`pg_version = "18.0"` and `assume_in_transaction = true`) with three custom
rules:

- **Kept squawk rules (14):** `adding-required-field`, `adding-not-nullable-field`,
  `adding-foreign-key-constraint`, `adding-serial-primary-key-field`,
  `ban-concurrent-index-creation-in-transaction`, `ban-drop-database`,
  `ban-truncate-cascade`, `ban-uncommitted-transaction`, `changing-column-type`,
  `constraint-missing-not-valid`, `require-concurrent-index-deletion`,
  `require-concurrent-reindex`, `transaction-nesting`, and `unused-ignore`.
  Style, timeout, Postgres 19-only, and blanket drop/rename rules are excluded
  in `.squawk.toml` because they produced no historical fixes or conflicted with
  expand/contract steps.
- **`DO` blocks:** the squawk and large-table rules also read the statements
  inside a `DO` block, in every branch, whether or not a guard would skip them.
  They read `EXECUTE` text built from constants with `||`, `format`, `concat`,
  `concat_ws`, `replace`, `quote_ident`, `quote_literal`, `quote_nullable` and
  `chr`; an unknown table or column name does not hide the statement. A block
  they cannot read fails as `unreadable-do-block`: write its SQL as plain
  statements, or put the text directly in the `EXECUTE`. SQL inside a function
  that a migration creates and calls is not read.
- **Unapplied SQL file (`unapplied-sql-file`):** editing or deleting DDL, grants or
  `web_contract_meta.contract_version` updates in `sql/web_v1.sql`,
  `crates/store/sql/web_v1.sql`, or any non-exempt file under `sql/` or
  `crates/*/sql/` fails unless the change's migrations provably produce the
  exact final definition. The lint runs the migrations in production order (all
  of `crates/cutover`, then all of `crates/store`) on top of the old file and
  compares the result with the new file, preserving whitespace inside SQL
  literals and quoted identifiers. What it cannot prove, it refuses:
  - Views, functions (with every option and argument type), tables, indexes and
    comments must end up equal to the file. A later rename, drop, `ROLLBACK` or
    stale replacement undoes an earlier match.
  - In a `DO` block, only statements that certainly run count. `IF`, `CASE`,
    loops, `EXCEPTION` blocks and anything after `RETURN` or `EXIT` do not. The
    exceptions are a loop over literal `VALUES` rows and the existence guards
    below. `EXECUTE` counts when its text is built from constants with `||`,
    `format`, `concat`, `concat_ws`, `replace`, `quote_ident`, `quote_literal`,
    `quote_nullable` and `chr`.
  - A `contract_version` update must match the version before it.
  - A new `GRANT` needs the same privilege, object and grantee in a migration.
    Removing a `GRANT` from the file needs the matching `REVOKE`.
  - A view that selects `*` from a view with new columns must be replaced after
    it, because PostgreSQL expands `*` when it creates the view.
  - Any other changed statement must be in a migration word for word.
  - When a change edits such a file, CI also refuses migrations that change a
    definition the edit leaves alone. The commit hook skips this, because the
    matching file edit may follow in a later commit.
  - A file whose definitions the migrations drop can be deleted. Neither
    `web_v1.sql` mirror can.
- **Supported commit workflows:** stage the watched SQL edit and its applying
  migration in the same commit (works on every branch, including a standalone
  local `main`). On a feature branch ahead of `origin/main` or `main`,
  migration-first split commits (migration in an earlier commit, matching
  watched SQL in a later commit) and `git commit --amend` also align with CI
  because the hook folds unmerged branch migrations against the branch base.
  SQL-first split commits (editing watched SQL without an applying migration)
  are always refused at commit.
- **Large-table index (`large-table-index-not-concurrent`):** `CREATE [UNIQUE]
  INDEX` without `CONCURRENTLY` on an existing table listed in `LARGE_TABLES` in
  `scripts/lint_migrations.py` fails. Indexes on brand-new tables created for
  the first time in the same migration pass. For existing large tables, start
  a standalone **single-statement** migration at byte 0 with
  `-- no-transaction` (exact lowercase prefix required by `sqlx`) and use
  `CREATE INDEX CONCURRENTLY`. Multi-statement `-- no-transaction` files are
  refused because `sqlx` sends the file in one PostgreSQL simple-protocol query,
  which executes inside an implicit transaction block.
- **Large-table volatile default (`large-table-volatile-default`):** adding a
  column with a volatile `DEFAULT` (including nested calls after commas such as
  `DEFAULT concat('evt_', gen_random_uuid())`), `SERIAL`/`IDENTITY`, or
  `GENERATED ... STORED` to an existing table in `LARGE_TABLES` fails because
  PostgreSQL rewrites the table under an `ACCESS EXCLUSIVE` lock.
- **Production-read compatibility (`production-read-incompatible`):** runs
  `scripts/check_migration_rollback_safe.py` on new and changed migrations
  against `HEAD` at commit and against the PR base in CI.

### LFG index rollout for migration 0520

Before applying 0520 on a live database, build the index outside the migration
transaction with [the concurrent index statement](../crates/cutover/migration-candidates/lfg_open_message_index.sql).
Run it once in autocommit mode. Check the index before starting or resuming:

```sql
SELECT indisvalid, indisready, pg_get_indexdef(indexrelid)
FROM pg_index WHERE indexrelid = to_regclass('public.idx_lfg_posts_open_message');
```

If both flags are true and the keys and predicate match the statement, skip
the build. An interrupted build can leave an invalid index. Follow the recovery
procedure below before retrying. Do not start 0520 during the build. With the
index in place, 0520 skips the scan. Its inline fallback builds the index on
fresh databases and would block writes through a scan on a populated database.

### Migration patterns

Write migrations that stay silent:

- New required column: `ADD COLUMN x bigint DEFAULT 0`, backfill existing
  rows, then add `CHECK (x IS NOT NULL) NOT VALID` and validate in a later
  migration. For volatile values on a large table, add the column nullable,
  backfill in batches, then set the default.
- New index on an existing large table: `-- no-transaction` at byte 0 with a
  single `CREATE INDEX CONCURRENTLY` statement (configure `lock_timeout` at the
  role or connection level, not as a second statement in the file). If an
  interrupted build fails before it is recorded, it may leave an invalid index,
  and a completed build may be unrecorded. Inspect both the named qualified
  index and the migration ledger before retrying: only if the migration is
  unapplied and the index exists, drop it with a standalone
  `DROP INDEX CONCURRENTLY IF EXISTS <schema>.<index>` command before retrying.
- New check or foreign key: `ADD CONSTRAINT ... NOT VALID`, then
  `VALIDATE CONSTRAINT` in a separate migration.
- Type change or drop: ship an additive expand migration and code change first,
  then contract in a later release.

## Rollback compatibility

A production rollback restores the previous Worker version and container
image, never the schema. `scripts/check_migration_rollback_safe.py` runs both
at commit (through `scripts/check-migrations.py`) and in the `migration-safety`
CI job. It refuses a new or changed migration that drops, renames, or tightens
a table, column, view, materialized view, function, type, or enum value that
the live source still references, or adds a `NOT NULL` column without a default.
It also checks `DO` blocks, function and procedure bodies, and SQL strings
passed to calls, and refuses dynamic `EXECUTE` SQL that it cannot read,
including raw `%s` interpolation, reassigned variables, and drops, renames, or
type changes with a dynamic target name.
Ship expand first, contract later. When the check matches an unrelated use of a
generic name, acknowledge it in the migration with `-- rollback-safe-drop: <name>`.
The check reads only this repository; a column `two-web-next` still reads needs
the same care.

## Website views

`sql/web_v1.sql` and its copy in `crates/store/sql` define the views the website
reads, but no deploy runs either file on an existing database. A pull request that
edits a view there also needs a migration that replaces the view, or production
keeps the old one. `0515_two_rank_web_views.sql` is the pattern: `CREATE OR REPLACE
VIEW`, only where the view exists, so owner, grants and columns stay. A test in
`crates/cutover/tests/support/two_rank_web_views.rs` compares its three views with
both files.

A database that has not applied the contract yet has no `web_v1` schema, so guard the
replacement. For an existing view, copy the `pg_class` guard from `0515` or use
`IF to_regclass('web_v1.<view>') IS NOT NULL THEN`. That guard skips a view that does not
exist yet, so a new view or function needs `IF to_regnamespace('web_v1') IS NOT NULL THEN`.

## Existing migration changes

Prefer an **additive new migration**, especially after a migration has shipped.
Do not remove, rename or renumber existing files. An added or changed migration
needs a justification that no entry of the baseline lock has. Several new files
may share a fresh one. When [a deploy stops on a drop](production-deploy.md),
postpone the drop in that file and keep the rest. If an exceptional edit is necessary before
rollout, intentionally replace that file's `sha256` **and** its `justification`
with a fresh explanation of the specific edit and why it is safe.
An unchanged justification (including whitespace-only changes) fails the
baseline comparison even when the checksum has been regenerated.

Changing this source lock does **not** change sqlx's applied-migration checksums
or make an edit safe on an already-migrated database. Database rollout and any
exception remain separate reviewed work; never modify database migration history
to satisfy this guard. The guard enforces a recorded explanation, while the
independent PR reviewer assesses its substance.

## Local fixtures and CI

```sh
PYTHONDONTWRITEBYTECODE=1 python3 scripts/test-check-migrations.py -v
python3 scripts/check-migrations.py --base-ref origin/main
```

Fixtures use temporary local files and Git repositories only. On the controller
they use `PAPERCLIP_RUN_SCRATCH_DIR` when supplied; no database, Rust compilation
or network access is involved. The checker defaults to the repository containing
the script; `--root` is available for fixtures/other checkouts.

The `migration safety` job runs these fixtures, `scripts/test_lint_migrations.py`,
`scripts/test_check_migration_rollback_safe.py` and the checker on every CI run.
The checker uses the PR base SHA on pull requests and the push-before SHA on
`main` pushes. Git history is fetched with
`fetch-depth: 0`, as documented by
[actions/checkout](https://github.com/actions/checkout#fetch-all-history-for-all-tags-and-branches).
Missing Git baselines fail closed. Symlinked migrations and ancestors (including
`crates` itself), and a symlinked `migrations.lock` itself, are rejected in
both the working tree and Git baseline, so Git and filesystem discovery cannot
silently disagree. A baseline without
`migrations.lock` is supported for the first introduction: baseline SQL bytes
are still compared.

Without `--base-ref`, the checker verifies current numbering and hashes only;
it cannot determine whether a justification was changed. CI always supplies the
baseline so edits accompanied by silent checksum rewrites and removals of both a
migration and its lock entry cannot pass.

The disposable PR database proof uses the common ancestor for the prior
binary and the selected merge commit for the candidate schema. If its
checkout and the PR event disagree, refresh the candidate by pushing the
branch against the current base.
