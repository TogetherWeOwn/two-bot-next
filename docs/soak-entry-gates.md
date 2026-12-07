# B2 soak entry gates — four ACTIVE hours

This doc **defines** the gates; it does not execute them. The approved policy is
four ACTIVE hours, replacing seven passive days and the passive 60-minute
pre-entry wait only. No other acceptance, security, release or production gate
is waived. The current deployed build, health, bindings, migration/ACL state
and live outcomes remain **NOT VERIFIED**; `T` stays unset until qualifying
preconditions are independently verified through existing reviewed paths.

Companions: [staging-soak.md](staging-soak.md) (lifecycle and acceptance),
[evidence-route.md](evidence-route.md) (expected/processed collection),
[container-readiness.md](container-readiness.md) (keepalive monitoring),
[gateway-recovery.md](gateway-recovery.md) (session persistence),
[migrations.md](migrations.md) (numbering and lock guard).

## Fence (applies to every gate)

- Staging only: the TWO Staging guild and the staging bot identity. The
  production bot and production guild are never touched.
- No tests, SQL, probes, migrations, imports, backup or restore against
  staging/production databases, except the single read-only query that the
  `staging-events-read` workflow runs ([evidence-route.md](evidence-route.md)
  step 2).
- After any credential denial: stop, record the exact error and owner, never
  substitute another credential.

## Gate 1 — container healthy at a pinned SHA

The staging deployment serves the pinned `main` SHA, and the process answers
truthfully. A merge does not prove staging deployment or qualification.
**Open question (flagged, not resolved by this edit):** `deploy-staging.yml`,
the workflow this gate used to verify, is removed; staging is now only
updated by `deploy-preview.yml`/`deploy-preview-cleanup.yml`, which do not
track every `main` merge. How to re-verify "staging serves the pinned SHA"
under that model needs an owner decision before this gate can be used again.
If qualifying evidence for the intended SHA is absent, keep the gate closed
and promotion held.

| Check | Verification command | Expected value |
|---|---|---|
| Deploy green | `gh run list --workflow deploy-staging.yml --branch main --commit <pinned> --limit 1 --json headSha,status,conclusion,url` | The latest run completed with `conclusion: success` on the pinned SHA; retain the exact-SHA rollout and qualification evidence. A newer merge or another SHA's run is not a substitute. |
| Liveness | `curl -s -o /tmp/health.json -w '%{http_code}' "$STAGING_WORKER_URL/health"` | `200`, body `{"status":"ok"}` |
| Readiness | `curl -s -o /tmp/readyz.json -w '%{http_code}' "$STAGING_WORKER_URL/readyz"` | `200` with `components` `[["process","ready"],["gateway","ready"],["database","ready"]]` (plus informational `jobs`) and `build_revision` exactly equal to the pinned SHA in the same response |

A historical green run for the pin does not prove it is still serving. Use the
existing reviewed staging readiness read path; a missing or mismatched live
`build_revision` keeps the gate closed, even when both endpoints return `200`.
`503` means the gateway is parked or starting — the gate is closed, not broken.
Any other non-200 status (500/1101/…) means the deploy is broken: file a repair
card, do not start the clock. `/health` 200 alone never passes this gate.

## Gate 2 — qualify entry (no passive wait)

There is no fixed passive wait before **T**. Passing Gate 1 or observing a
healthy interval does not by itself qualify entry. Verify the preconditions in
[staging-soak.md](staging-soak.md) through the existing reviewed paths: pinned
build and health, current bindings, database identity, migration/ACL state, and
an existing reviewed evidence path for joins, voice, messages and slash. A
missing, failed or unknown fact keeps the gate closed and `T` unset.

ACTIVE requires exact qualified build/process/environment identity and actual
representative expected-versus-processed joins, voice, messages and slash with
affirmative all-family coverage and zero loss, not empty/idle/health-only
counts. The [B2 evidence contract](staging-soak.md#unresolved-acceptance-terms-and-evidence-gaps)
requires one-minute sampling from entry through completion, including hours 1–2,
and 120 distinct mature minute-spaced samples in hours 3–4. No rapid-poll
substitution is allowed. Four ACTIVE hours remains the conservative envelope,
not clock acceptance or a supported shorter alternative.

The all-family live sample producer/fixture executor, numeric memory/RSS
growth/headroom/error-spike criteria and separately authorized startup/cleanup-
inclusive long-use grant remain unsupported. The offline seam omits slash and
is not live qualification. B2 remains **NOT VERIFIED**, `T` **unset**, B4
**NO-GO**. Engineering Lead owns technical disposition and Chief of Staff
continuation, not a falsely appointed live qualification executor or an unnamed
old CTO question. Preserve existing credential/rehome/incident holds.

The fixed 60-minute spacing is retired; there is no elapsed-time requirement or
replacement timed window. Preserve the former window's non-timing stability
checks between the Gate 1 readiness probe and the final pre-`T` probe:

| Check | Verification | Expected value |
|---|---|---|
| No readiness alerts | Worker-log query for `container_unready_alert` between the two probes | `0`; a `container_unready_recovery` without a preceding alert is fine |
| No deployment | Existing authorized workflow execution-attempt verification for `main` over the recorded probe interval, including reruns and executions spanning either probe | `0` deployment executions; missing or incomplete attempt evidence closes the gate |
| Final readiness | Same `/readyz` curl as Gate 1, before writing `T` | Meets Gate 1 readiness expectations, including the pinned `build_revision` |

Record the Gate 1 and final readiness probe timestamps as UTC in `GATE1_UTC`
and `FINAL_UTC`. This paginated, explicitly read-only listing discovers
main-branch runs for the staging workflow; it is **not** a no-deployment proof:

```sh
gh api --method GET --paginate repos/TogetherWeOwn/two-bot-next/actions/workflows/deploy-staging.yml/runs -f branch=main -F per_page=100
```

Do not count only runs whose `created_at` falls between the probes: an older run
can be rerun during that interval, and an execution spanning a probe can deploy
inside it. Require independently verified execution-attempt and overlap coverage
through the existing authorized read path before recording zero deployments.
A successful listing or zero newly created runs is not that coverage. Any
query failure, deployment execution or missing/incomplete attempt evidence
closes Gate 2 and keeps `T` unset. No new attempt collector, verification route
or execution authority is supplied by this document.

The alert query counts only emitted `container_unready_alert` records. Short
failure streaks can recover below the configured threshold without an alert or
recovery log ([readiness runbook](container-readiness.md)); an empty alert query
does not prove there were no brief unready streaks.

Any alert, deploy or non-200 probe closes Gate 2 until the cause is resolved
and the Gate 1 preconditions pass again. Re-run the readiness checks; do not
start a new fixed-duration window. Do not treat elapsed time, a first `/readyz`
200, source-level fixtures, historical packets or this document as proof of
live coverage. The existing protected-binding and migration/ACL verification
work remains required; this page creates no duplicate route or task.

## Gate 3 — migrations applied to the pinned head

Source lock and staging database agree that every migration through the pinned
head is applied. Agents never run schema changes; the staging ledger is
reconciled through the authorized migration-verification path.

| Check | Verification command | Expected value |
|---|---|---|
| Lock clean | `PYTHONDONTWRITEBYTECODE=1 python3 scripts/check-migrations.py --base-ref origin/main` | exit `0` |
| Staging applied | operator-held migration-verification receipt for the staging `two_bot` database | applied head equals the lockfile head (re-derive from `migrations.lock` at execution time; do not hard-code) |

The checker proves source numbering/immutability only — it never queries
staging. A missing migration (e.g. a gap like the previously reported 0123 /
0200 / 0210 / 0331–0334 / 0351 family) closes the gate until the authorized
path applies it and produces a receipt. Routing evidence is not completion
evidence.

## Gate 4 — existing evidence record

Use only the existing approved soak record and reviewed evidence route. This
gate does not create a new receipt schema, collector, origin or overflow path.

| Check | Verification | Expected value |
|---|---|---|
| Existing record | Inspect the approved soak record through its existing board view | It must preserve expected/processed evidence and gaps for all four families plus pinned deployment identity; whether it currently supports this is **NOT VERIFIED** |
| Offline packet tooling | Existing offline evidence test suite on the pinned SHA | It must pass before packet tooling is used. If absent or failing, record tooling **NOT VERIFIED** and keep `T` unset. A pass verifies offline reconciliation only; it does not prove a deployed build, live event coverage or staging acceptance. |

Record `T` in the existing approved record only after Gates 1–4 and every
qualifying precondition pass, and only if that record and its route are
independently verified. Otherwise leave `T` unset. Do not announce or write to
a parent card as part of this runbook. Missing/unknown intervals remain UNKNOWN
and historical records remain intact.

## Gate 5 — qualifying-clock rules

- The `2026-09-30T20:11:06Z` gateway-ready observation is a **failed
  historical attempt, not a qualifying clock**. The outage breaks continuity;
  October 7 20:11:06Z is invalid as a qualifying finish. Preserve this historical
  record unchanged.
- `T` starts only after Gates 1–4 and all qualifying preconditions pass, recorded
  as UTC in the existing approved soak record. The first `/readyz` 200, a
  passive wait or an elapsed-time calculation is not `T`; if any input is
  unknown, `T` remains unset.
- Predeclare the incomplete-attempt stop at `T+4h` only within a separately
  authorized startup/cleanup-inclusive long-use grant; no grant means no start.
  The 40min automatic holder cannot authorize B2. Gap, expiry or incomplete
  evidence at the boundary means INSUFFICIENT/FAIL: safely release/expire, hold
  and route exact missing proof; no silent reset or renewal.
- The conservative acceptance envelope is **four ACTIVE hours**. Joins, voice, messages and
  slash remain required; zero missed events is required across the interval.
- Sample every minute from entry through completion. Hours 3–4 require
  **120 distinct mature minute-spaced temporal samples**, one for each minute
  across those two hours. These are required, not best-effort. Missing evidence
  yields NOT VERIFIED, never PASS; preserve failed/UNKNOWN intervals and all
  historical records without erasure or reclassification.
- Every actual outage must recover in **under 60 seconds**, measured from the
  actual outage start to verified recovery. Deploy-finish-to-first-ready remains
  a separate workflow interval and cannot substitute for that recovery
  measurement.
- Measure outage-start-to-recovery offline with `scripts/gate5_outage.py`
  (fixtures only; it never touches staging or production):
  `python3 scripts/gate5_outage.py tick-log.jsonl --interval-start START --interval-end END`,
  where `START`/`END` are the UTC acceptance-interval bounds from the approved
  soak record. Input is JSONL, one object per line in time order, each with a
  UTC-offset `ts` and an `event`: `readyz_ok` (recovery), `readyz_fail`
  (outage start, with a non-200 `status`), or `tick_missed` (outage start).
  Fail-closed: PASS needs declared-interval coverage (first record no more than
  60 s after the interval start, last record at or after the interval end) with
  no silent gap over 60 s and no unknown intervals; a window still open at the
  log end stays UNKNOWN (`end: null`, `outage_seconds: null`, with
  `outage_seconds_min` as the lower bound); missing evidence is NOT VERIFIED,
  never PASS; a recovered outage at or over 60 s, or an open window already
  reaching 60 s, is NEEDS WORK. Exit status is nonzero unless the verdict is
  PASS, so CI and wrappers fail closed. The tool reads a committed JSONL tick
  log; there is no live producer. A pass verifies offline reconciliation only;
  it does not prove a deployed build, live event coverage or staging
  acceptance, so the Gate 5 recovery measurement stays NOT VERIFIED until a
  reviewed log source exists.
- A [historical staging workflow comment](https://github.com/TogetherWeOwn/two-bot-next/blob/057a4b2cc0d67439c92eded1d25421852d32840f/.github/workflows/deploy-staging.yml#L10-L12)
  warns of a **95–139-second gateway drop per deploy**. A separate historical
  staging note records a **92–139-second redeploy**
  ([boot-window record](discord-send-admission.md#cancellation-crash-unavailable-storage-and-recovery)).
  These ranges are not verified outage-start-to-recovery measurements.
  Interrupting planned redeploys count as actual outages by default;
  historical warnings are not waivers. These exercises cannot establish PASS
  without independently measured under-60-second recovery and separately
  authorized stop/restore and budgets.
- Flat memory and no error spikes remain requirements. Numeric RSS/error
  definitions are unaccepted; the historical B1 RSS receipt is not a new B2
  numeric criterion.
- The approved exercise set—three redeploys, two drops, Neon idle-hit and
  actual 429 categories—still needs exact reviewed budgets, an independent stop
  and restore arrangements before execution. This gate does not authorize live
  faults, load, dispatch or a new evidence/fault mechanism.
