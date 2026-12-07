# Staging E2E run record

Every staging end-to-end run of two-bot-next is recorded in one template so
QA verdicts are comparable across runs: which revision was deployed, which
deploy run put it there (the `deploy_staging_run_id` field, named for
history — record whichever workflow run deployed staging, for example a
`deploy-preview` run), which commands were exercised with
timings, pass/fail per command, failure-signature reference, tester
identity, cleanup result and the verdict. One run, one record. This is a
**staging-only** record: it never covers production.

## Files

- Template: copy this document's table (Human record) and fill every row.
- Machine-readable schema: `staging-e2e-run-record.schema.json` (same
  directory). The schema is normative when the two disagree.
- Validator: `python3 scripts/check_run_record.py --record <file.json>`
  (offline, standard library only). CI runs it against the schema plus the
  checked-in mock example on every push.
- Mock example: `scripts/fixtures/staging_e2e_run_record_mock.json`
  (clearly labelled `"mock": true`; it proves the shape, not staging).
- Generator for the read-mostly smoke: `python3 scripts/staging_smoke_run.py`
  writes a validated record (see
  [Live read-mostly smoke run](staging-slash-smoke.md#live-read-mostly-smoke-run)).

## What this template does not do

- It does **not** define failure signatures. A failing command row cites an
  opaque `failure_signature` ID into the separate failure-signature triage
  runbook; interpreting or triaging that signature is out of scope here.
- It does **not** parse evidence. Summarising gateway logs or soak evidence
  into verdicts belongs to the soak-evidence parser, not this record.
- It does **not** replace a QA verdict. The record is the evidence the
  verdict cites; the verdict itself is a `QA <head sha>: PASS` or
  `QA <head sha>: NEEDS WORK` comment with the record attached.

## Human record (copy and fill)

```markdown
# Staging E2E run: <run-id>

- Revision: <40-char commit SHA>
- Deploy-staging run: <numeric GitHub Actions run id>
- Worker version: <from the staging deployment receipt, when known>
- First /readyz 200 (UTC): <redeploy-gap measurement, when known>
- Guild: TWO Staging (staging guild id on file with the operator)
- Window (UTC): <start> to <end>
- Tester: <name, handle or role; never a token or credential>
- Plan: <which checklist rows or smoke scope this run covered>
- Mock: no (omit this line on real runs)

## Commands

| # | Command | Started (UTC) | Duration | Result | Expected | Actual | Failure signature | Evidence |
|---|---------|---------------|----------|--------|----------|--------|-------------------|----------|
| 1 | /rank | | | pass/fail/skipped | | | (fail only) | |
| 2 | | | | | | | | |

## Cleanup

- Result: restored / pending / not_applicable
- Notes: <what was restored through the normal UI/API, or what is pending and who owns it>

## Verdict

- Disposition: PASS / NEEDS WORK
- Summary: <one or two sentences: what passed, what failed, next step>
- Follow-ups: <public issue numbers or plain descriptions; no secrets>
```

## QA verdict work-product columns

The QA verdict work product for a staging run fills these columns. Every
column is required; write `unknown` only where the column explicitly allows
it:

| Column | What to fill | Example |
|---|---|---|
| `run_id` | Unique run label | `staging-e2e-2026-10-04-001` |
| `revision` | Exact deployed commit SHA (40 hex chars) | `c3efe26b…` (full SHA) |
| `deploy_staging_run_id` | Numeric run id of the workflow that deployed staging (any workflow, for example `deploy-preview`) | `37154963396` |
| `command` | Command as invoked | `/rank` |
| `started_utc` | Invocation time, UTC ISO-8601 | `2026-10-04T00:12:03Z` |
| `duration_ms` | Invocation to observed reply, whole ms | `842` |
| `result` | `pass`, `fail` or `skipped` | `pass` |
| `expected` | One line: what the fixture should produce | `rank card for the fixture member` |
| `actual` | One line, sanitized: what was observed | `rank card shown; no other guild data` |
| `failure_signature` | Opaque runbook ID; required on `fail`, omit otherwise | `SIG-TIMEOUT-AUDIT-003` |
| `tester` | Who ran the commands (never a credential) | `QA & Release Engineer` |
| `cleanup` | `restored`, `pending` or `not_applicable` | `restored` |
| `verdict` | `PASS` or `NEEDS WORK` plus one-line summary | `PASS — 6/6 commands, fixtures restored` |

Rules the validator enforces: `revision` is 40 lowercase hex characters;
`deploy_staging_run_id` is digits; every command has a non-negative
`duration_ms`; every `fail` row carries a `failure_signature`; a record with
any `fail` row and a `PASS` verdict is rejected (a run with a failed command
must be `NEEDS WORK`); records with
`"mock": true` are rejected as real evidence (the mock example is the only
file allowed to carry it). Every `*_utc` timestamp (`window.start_utc`,
`window.end_utc`, `commands[].started_utc`, `deployment.first_readyz_utc`)
must be timezone-aware UTC: a trailing `Z` or an explicit zero offset
(`+00:00`, `+0000`); negative zero (`-00:00`, `-0000`) is accepted and
normalizes to UTC. Naive timestamps (no suffix), nonzero offsets and
impossible calendar dates fail. Duplicate object keys at any depth are rejected in
both the record and schema, before a repeated field can hide a value or override
the mock label. Public-safety failures report only the JSON path and marker
pattern, never the matched value; they stop validation before schema diagnostics
can echo the same value. Secret-shaped path keys are redacted too.

Input limits: a record or schema may nest at most 32 container levels
(`MAX_NESTING_DEPTH` in the validator). Deeper input, and input the decoder
refuses (a recursion overflow or an oversized integer literal), is refused
with a fixed diagnostic. Bytes that are not UTF-8 are refused with their byte
offset. None of these diagnostics echo raw bytes or values.

Execution window: `window.end_utc` must not precede `window.start_utc`.
Every `commands[].started_utc` must fall within `[start, end]`, and its
completion (`started_utc` + `duration_ms`) must not exceed the window end.
`deployment.first_readyz_utc` is not ordered against the window: a
deployment may predate command execution. Malformed or incomparable
timestamps fail safely with path-only diagnostics (no values echoed); this
ordering check does not define which suffixes count as UTC — that is the
separate UTC-representation rule.

Timestamp-precision policy: instants compare exactly as parsed, preserving
fractional seconds. The producer emits second-precision window bounds, so a
completion less than one second past a fractionless end is truncation
allowance, not an impossible window. A completion at or past end + 1s, or
any overrun past a fractional end, is rejected. Command starts have no
allowance.

## Collection bounds

- Keys are opaque fixture aliases in the human record; raw member, channel
  and message IDs stay with the tester and never enter the record.
- No tokens, secrets, private URLs or internal tracker IDs in any record,
  filename or evidence pointer. Failed-auth details name the expected
  credential and the exact error only.
- A missing revision, missing deploy run id, missing timings or missing
  cleanup result is NEEDS WORK, not a silent waiver.
- A CI unit result alone does not prove a staging Discord effect; the record
  cites the staging run it describes.
