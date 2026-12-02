# T0 acceptance smoke contract

Offline T0 acceptance contract for the production cutover: what `/readyz`,
the gateway, the command surface, and the denial copy must look like before
the GO decision. No staging execution; the staging journeys in the sibling
supply slice execute *against* this contract.

Source revision: `27d22b42` (`origin/main` at authoring, includes PR #425
actionable denial copy and PR #448 fixture alignment). Machine-readable
companion: `t0-acceptance-smoke-contract.json` (same directory). Every
expectation cites the code that produces it.

> **"Post-425" means PR #425** (commit `96e700da`: actionable denied-path
> copy with next steps), **not HTTP 425 Too Early.** No 425 status code
> exists anywhere in this contract.

## 1. `/readyz` shape

- `GET /readyz` returns **200 only when every component is ready**, else
  **503** with the per-component breakdown — never a bare error string
  (`crates/bot/src/server.rs:1-7`).
- Liveness is separate: `GET /health` and `/healthz` always return 200
  `{"status": "ok"}` when the process answers (`crates/bot/src/server.rs:68-70`).
- Statuses serialize lowercase (`ready`, `starting`, `down`); `ready()` is
  all-ready, so `starting` counts as not-ready
  (`crates/core/src/health.rs:10-40`, test at `crates/core/src/health.rs:204-211`).
- Expected T0 200 body: `components` =
  `[["process","ready"],["gateway","ready"],["database","ready"],["token_invalid","ready"]]`,
  no `gateway_failure` field, `jobs` map informational only, plus
  `build_revision`/`build_id` compiled in (`crates/bot/src/server.rs:86-140`;
  `JobStatus` shape `crates/bot/src/jobs.rs:23-31`).
- T0 must compare `build_revision`/`build_id` to the deployed SHA
  (`crates/bot/src/server.rs:110-116`).

## 2. Gateway healthy state

`GatewayState` (`crates/bot/src/gateway.rs:52-82`):

| State | `/readyz` component | Meaning |
|---|---|---|
| `Connected` | `ready` | Shard connected and identified — **the only healthy state** |
| `Armed` | `starting` | Token present, supervisor (re)connecting |
| `Unconfigured` | `down` | Missing prerequisites, shard parked |
| `Draining` | `down` | Reception stopped, effects draining (set on SIGTERM/SIGINT) |

Ready rule (`crates/bot/src/server.rs:158-171`, pinned
`crates/bot/src/server.rs:424-429`): 200 only with gateway `Connected`
**and** database ping true. `Connected` without database is still 503
(`crates/bot/src/server.rs:448-459`).

Two 503s that are truthful, never acceptance:

- `token_invalid: down` forces 503 while `/health` stays 200
  (`crates/bot/src/server.rs:240-279`); the latch sets on a
  bot-authenticated 401 (`crates/discord/src/ratelimit_guard.rs:217-220`).
- `gateway_failure` appears **only after** the gateway task records a
  failure, as exactly `{"phase":"durable_gateway","class":"<token>"}`
  (`crates/bot/src/server.rs:386-421`); the 12 fixed snake_case class
  tokens live in `crates/bot/src/gateway_failure.rs:33-59` and the shape in
  `crates/bot/src/gateway_failure.rs:100-103`. Never error text.
- Failing jobs never change readiness — only the `jobs` map
  (`crates/bot/src/server.rs:282-342`).

## 3. Top command-surface presence

The publish set (`InteractionRouter::publish_set`,
`crates/core/src/router.rs:817-855`) with all gates on is **32 built-ins**,
guild-only (`dm_permission` false throughout), in legacy publish order
(pinned `crates/core/src/router.rs:1412-1440`):

`rank`, `leaderboard`, `help`, `privacy`, `reopen` (core), `attendance` (scorecard), `command`,
`command-remove`, `command-list`, `command-inspect`, `schedule`, `schedule-remove`,
`schedule-list`, `sticky`, `sticky-remove` (automation), `rsvp`,
`rsvp-attendance`, `lfg`, `lfg-close`, `feed-add`, `feed-remove`,
`feed-list`, `feed-inspect` (announcements), `ban`, `tempban`, `kick`,
`timeout`, `warn`, `purge`, `slowmode`, `lockdown`, `unlock` (moderation).

First definition wins, built-in names are reserved, Discord's 100-command
ceiling applies; DB-backed custom commands are dynamic and not listed.

The T0 smoke spot-checks the top five — one per routing family — which route
to their handlers with **no router-owned reply** (success text belongs to
the feature slice; `response_for_slash` is `None`):
`crates/discord/tests/top5_reply_fixtures.rs:166-172` (`TOP_FIVE`),
routing proof `crates/discord/tests/top5_reply_fixtures.rs:196-213`.

| Command | Handler | Gate |
|---|---|---|
| `/rank` | `Rank` | none (open) |
| `/leaderboard` | `Leaderboard` | none (open) |
| `/rsvp` | `Rsvp` | none (open; announcements-off refuses) |
| `/lfg` | `Lfg` | `Manage Events` (`8589934592`) |
| `/ban` | `Moderation(Ban)` | `Ban Members` (`4`) |

Permission bits: `crates/core/src/commands.rs:240-246`. Open-command proof
(`rank`/`leaderboard`/`rsvp` route with zero bits):
`crates/discord/tests/top5_reply_fixtures.rs:216-237`.
Permission-gate proof (`lfg`/`ban` refuse at 0, route with the bit):
`crates/discord/tests/top5_reply_fixtures.rs:278-334`.
Guild fence: foreign/missing guild is `Ignore` except moderation, which
answers `GuildRestricted`:
`crates/discord/tests/top5_reply_fixtures.rs:372-424`.

## 4. Post-425 denial copy

Every refusal is an ephemeral type-4 callback with exact content and
suppressed mentions (`crates/discord/src/interactions.rs:142-156`; wire
proof `crates/discord/tests/top5_reply_fixtures.rs:337-355`; lifecycle
matrix `docs/interaction-replies.md:42-48`). Source of truth:
`crates/core/src/router.rs:86-100` (constants) and
`crates/core/src/router.rs:251-270` (`RouterRefusal::message`).

- Unknown slash names: `UNKNOWN_COMMAND_REPLY` =
  "I don't recognize that command. It may have been removed or renamed —
  pick it again from the / command list."
  (`crates/core/src/router/replies.rs:11`).
- Stale buttons/menus: `EXPIRED_COMPONENT_REPLY` =
  "That button or menu has expired. Run the command again to get a fresh one."
  (`crates/core/src/router/replies.rs:14-15`).
- Feature-off refusals name the admin-only host-setting path, not a Discord
  role: automations / announcements / moderation / scorecard variants in
  §4 of the JSON fixture.
- Permission refusals name the Discord permission and who grants it: `You
  need the Manage Server permission …`, `You need the Manage Events
  permission …`, and per-verb moderation template `You need the {permission}
  permission to use /{command}. Ask a server moderator or admin to grant it.`
  Permission display names (`crates/core/src/moderation.rs:104-112`); the
  template never leaks the internal `moderation.ban` id
  (`crates/core/src/router.rs:260-268`).
- Top-five primary refusals (pinned
  `crates/discord/tests/top5_reply_fixtures.rs:177-193`): `rsvp` →
  announcements-disabled; `lfg` → Manage-Events-required; `ban` → "You need
  the Ban Members permission to use /ban. …".
- Generic handler failure keeps the `ref` correlation id and adds a retry
  hint: `Something went wrong (ref {13-character interaction ref}). Please try again — if it
  keeps happening, share this reference with a server admin.`
  (`crates/core/src/router/replies.rs:336-338`).

## 5. T0 smoke checklist

The executor copies this table onto the execution card at first `/readyz`
200 on the production revision (`T_0`) and marks each row PASS/NEEDS WORK
with the observed value. Any NO-GO row aborts to the rollback path in
`cutover.md`, never a retry loop.

- [ ] `/health` 200 `{"status": "ok"}` (§1).
- [ ] `/readyz` 200 with the exact §1 body; `gateway_failure` absent;
  `build_revision`/`build_id` match the deployed SHA (§1).
- [ ] Gateway component `ready` (Connected); 503 parked is truthful, never
  acceptance (§2).
- [ ] No `token_invalid: down`; no `gateway_failure` class present (§2).
- [ ] All 28 commands present in publish order, guild-only (§3).
- [ ] Top five route: `rank`/`leaderboard`/`rsvp` open, `lfg` needs Manage
  Events, `ban` needs Ban Members (§3).
- [ ] Unknown name → re-pick copy; stale control → expired-control copy (§4).
- [ ] Disabled-feature denial names the host-setting enable path (§4).
- [ ] Permission denial names the Discord permission + granter, never a
  `moderation.*` id (§4).
- [ ] Generic failure carries `ref` + retry hint (§4).
- [ ] GO only with every row PASS plus the §5 decision record in
  `cutover-preflight-checklist.md`.

## Offline verification

Authoring is offline: no staging execution, no Operator path. Validate the
artifacts without network, database, or Discord:

```sh
python3 -c "import json; json.load(open('docs/t0-acceptance-smoke-contract.json'))"
cargo fmt --all -- --check
```

`cargo clippy` / `cargo test` (including
`crates/discord/tests/top5_reply_fixtures.rs` and
`crates/bot/src/smoke_error_contract_tests.rs`) run in hosted CI on the
exact head; this worker cannot compile `ring`/`rustls` locally.

## Optional operator handoff report

The offline report prints advisory JSON. Exit 0 confirms output. In `handoff.json`, set `expected` to the verified serving window.

- `environment` (`staging` or `production`) and `build_revision`, `build_id`, `deploy_id` from `/readyz`. Production binaries retain their original staging deploy stamp.
- `image_digest` (the manifest digest including `sha256:`), `worker_version` and `application_id` (UUIDs), `start` and `end` (UTC with `Z` or a zero offset, preserving fractions).

Optional `observations` entries keyed by `help`, `naming`, or `gateway` hold `window` (same fields as `expected`) and `sha256` (64 lowercase hex digits for the exact file bytes).
Include an entry only when existing evidence independently ties those bytes to that window. Keep the original provenance in the handoff.

Include any independently verified in-window serving identity readbacks in the
optional `serving_readbacks` array. Each object uses the seven identity fields
from `expected` (everything except `start` and `end`) plus `utc`, the readback
time in the same UTC format. Use readbacks of the same environment. An invalid
readback or one outside the inclusive bounds gives exit 2.

A differing identity anywhere inside the window sets `window_status` to
`interrupted` and marks every supplied observation `mismatched`, withholding
Help, naming and gateway results. This includes a different deploy or Worker
version at the same source revision, even if the original identity serves again
by the end. Retain the interrupted watch as evidence and report against a new,
independently verified single-deploy window. Matching or absent readbacks add
no continuity proof. The verified window and per-file attribution are still required.

```sh
python3 scripts/t0_acceptance_report.py --handoff handoff.json \
  --help-report help.json --naming-report staging-voice-naming-evidence.json \
  --gateway-report passive-gateway-summary.json
```

- **Help.** Use the saved Help report and #2463's staging-window check for branding readbacks and deletions.
- **Naming.** Use the #2464 fixture report for same-room occupied, empty before cleanup, and occupied-again readbacks. Record creator-rename HTTP 403 separately.
- **Gateway.** Use the saved `passive_gateway_summary.v1` with its verified application and single-image window. The report compares both capture bounds to the attributed serving bounds at full precision. Only committed READY or RESUMED indicates observed readiness. Endpoint denial needs explicit passive evidence. See #2075 for separate hosted checkpoint coverage.

Legacy successful gateway summaries contain only the verdict, build SHA and
signal counts. The report still accepts this format for staging with the
existing independent attribution. Production marks it `unverified` when the
other checks match. To use a legacy capture for production, regenerate the
summary offline from its retained valid packet and verified bounds, then bind
the new file's exact hash. Omit the report if that packet is unavailable.
Unknown or malformed summary formats earn no observation credit.

### Production execution card handoff

After the authorized watch establishes the exact serving window, copy the
Help and naming observations from the [execution card](production-deploy.md#watch-rows-one-per-finding-and-per-checkpoint)
into one local TSV file per signal. Use UTF-8 and LF line endings. Include only
the four columns `utc`, `signal`, `observation` and `disposition` with the
header shown below. Use the exact codes shown for the signal and observation.
Keep the card and underlying readbacks as provenance. Omit raw messages,
names, member or room IDs, URLs and free-text diagnostics.

Record Help as `pass` when the approved branding readbacks and deletions
are complete. For naming, use the approved occupied, empty-before-cleanup and
occupied-again readbacks on one room. Record each transition once and give
passing transitions increasing UTC timestamps. Use `fail` for an observed
failure and `not_observed` when the card explicitly records an unavailable
check. Use the card's in-window UTC timestamp for every row.

Save the independently verified serving identity and bounds in `window.json`
with the same fields as the report's `expected` window. This example uses a
synthetic window and synthetic watch rows for both signals.

```json
{
  "environment": "production",
  "build_revision": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
  "build_id": "900-1",
  "deploy_id": "2026.11.25.1+aaaaaaa",
  "image_digest": "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
  "worker_version": "11111111-1111-4111-8111-111111111111",
  "application_id": "22222222-2222-4222-8222-222222222222",
  "start": "2026-11-25T02:00:00Z",
  "end": "2026-11-25T02:05:00Z"
}
```

```sh
printf '%s\t%s\t%s\t%s\n' utc signal observation disposition \
  2026-11-25T02:01:00Z help branding-readbacks-and-deletions pass > help.tsv
printf '%s\t%s\t%s\t%s\n' utc signal observation disposition \
  2026-11-25T02:02:00Z naming empty-room-rename pass \
  2026-11-25T02:03:00Z naming occupied-room-return pass > naming.tsv
python3 scripts/assemble_production_watch.py --signal help --rows help.tsv \
  --window window.json > production-help.json
python3 scripts/assemble_production_watch.py --signal naming --rows naming.tsv \
  --window window.json > production-naming.json
```

Each command writes a `production_watch.v2` JSON report on exit 0. It contains
the signal, the validated serving identity and bounds from `window.json`, and
the projected rows. The report compares that embedded window with the
independent handoff at full timestamp precision. Differing identity or bounds
give `mismatched` even when every row timestamp fits both windows. The
independent handoff still establishes the serving window and ties the file's
exact hash to it.

A missing row, an invalid field or a timestamp outside the verified bounds
gives exit 2 with an empty stdout. For example, removing the occupied-room row
or changing its timestamp to `2026-11-25T02:05:00.000000001Z` causes refusal.
Use fresh output paths and bind only files from successful commands.

Legacy `production_watch.v1` receipts lack the assembler window and receive
`unverified` when their outer binding checks match. Keep them as historical
records. To use the original evidence, assemble a new receipt from the retained
approved TSV and its original independently verified serving window, then
independently bind the new file's exact hash. Omit the report if that provenance
is unavailable.

1. In `handoff.json`, use `environment: production` in the independently
   verified `expected` window. When the approved card evidence independently
   ties a saved file to its serving window, record that window and the file's
   exact `sha256sum` under `observations.help` or `observations.naming` as
   appropriate. For a combined report, use a passive
   gateway summary from the same application and single-image window, with
   UTC-second bounds and a span of at most 30 minutes. When the observations
   cover different windows, run the report separately for each verified window
   and supply only files attributed to it.
2. Run the offline report with the saved files. Omit a flag when its file is
   unavailable. The staging Help and voice fixture formats are only accepted
   for staging handoffs.

```sh
python3 scripts/t0_acceptance_report.py --handoff handoff.json \
  --help-report production-help.json --naming-report production-naming.json \
  --gateway-report passive-gateway-summary.json
```

| Readback | Complete | Failed or mismatched | Unavailable |
|---|---|---|---|
| Help | `attributed`, `result: readbacks_and_deletions_recorded` | `attributed`, `result: probe_failed` | `missing` file or `attributed`, `result: not_observed` |
| Naming | `attributed`, `result: transitions_recorded` | `attributed`, `result: probe_failed` with `missing_transitions` if another readback is unavailable | `missing` file or `attributed`, `result: not_observed` with `missing_transitions` |
| Serving identity | `attributed` requires matching window and file hash | `mismatched` for another build, window, file hash, or row timestamp outside the window | `unverified` for missing attribution or invalid input. An incomplete `expected` is a handoff error (exit 2) |
| Gateway | `attributed`, `readiness: observed` for a committed READY or RESUMED | `mismatched` for a service or build conflict or differing capture bounds. A recorded close or failed reconnect appears in `signals` | `missing` file, `unverified` invalid or unusable summary, or `attributed`, `readiness: not_observed` without committed readiness |

Exit 0 confirms that the report was printed. Read each row's `status` and
`result` and consult the card for observations outside the verified window.
A gateway summary can flag an existing mismatch before its hash is bound.
The capture bounds catch a summary attached to the wrong time window. The
hash binds the saved bytes, and the independent readback still supplies the
application and serving identity even when revision and bounds coincide.
The report marks endpoint denial `observed` only for a v2 passive receipt
with an in-window UTC timestamp after the exact file hash, revision, capture
bounds and independent serving attribution match. The report prints the
receipt time as `endpoint_denial_at`. A v1 or absent, invalid or mismatched
receipt leaves endpoint denial `unverified`. Readiness and generic gateway
failures carry no endpoint-policy credit. Retain the approved source and
independent serving readback with the execution card per
[gateway recovery](gateway-recovery.md#recording-endpoint-policy-evidence).

```sh
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s scripts/ci -p test_t0_acceptance_report.py -v
```
