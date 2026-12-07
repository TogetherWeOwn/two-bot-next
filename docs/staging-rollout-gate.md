# Intended staging rollout acceptance

`deploy-staging.yml` starts only on `workflow_dispatch`; a merge never starts
it. Dispatch is not accepted-SHA admission, and staging migration remains a
separate workflow. `scripts/staging_rollout.py` gates the intended Wrangler
deployment. Order: ownership-control `preflight`,
`prepare`, Wrangler deploy, `receipt`, ownership-control `deployment-takeover`,
`verify`. `preflight` and `deployment-takeover` live outside
`staging_rollout.py`. Readiness cannot be proven before the takeover, because a
fenced or non-owner singleton refuses `/readyz`; the Wrangler receipt is local
and is therefore accepted before ownership moves. Any failed step after a
successful deploy triggers a conditional automatic
rollback attempt by the workflow: `deploy-staging.yml` runs
`scripts/worker_container_rollback.py rollback` when both the `deploy`
and `snapshot` steps succeeded and a later step fails (receipt validation,
ownership takeover, `verify`, or the error-rate gate);
`scripts/staging_rollout.py` itself performs
no rollback. On success the pre-deploy Worker version **and** container image
are restored before takeover and the run stays red — the restore
recovers service, it never certifies the failed build. Without a successful
deploy and snapshot there is nothing to restore, so no rollback is attempted.
Routine deploys refuse a fenced or uninitialized owner before replacing either
component. Use the authorized `release_fence` path to restore a staging baseline.
The helper additionally requires a proven finite-policy target and the original
run's grant. Receipt/takeover failures precede grant acquisition, so their
conditional rollback invocation refuses before mutation with
`staging_restore_window_missing`. They do not restore the predecessor; reconcile
serving version, rollout and ownership, then repair through roll-forward. A
failed step alone proves neither that the new build is serving nor that the
predecessor is unchanged.
The gate does not
accept a health response from an old singleton. This is a **staging-only** gate,
not production authorization or a migration tool. Operators can preview the
ordered restore plan for a receipt without any mutation via
`scripts/worker_container_rollback.py rollback ... --dry-run`, which validates
the receipt identically to the live path and exits 0.

If the forward gate rejects a `/readyz` 200 with `serving_worker_mismatch` or
`serving_image_mismatch`, the `staging-rollout-evidence` artifact may include
`evidence.readyz-mismatch.json`. This sidecar is best-effort: a write failure
never changes the original rejection. Pinned drills use the deployed commit's
verifier, so older pins may not produce it.

The sidecar records the child run/attempt, sample receipt time in UTC, and
expected and observed identities (`absent` or `invalid` where applicable).
Multiple Worker version headers are ambiguous and recorded as `invalid`.
`request_id` is the response's `x-request-id` only if it matches the existing
format; the gate does not generate one.
The control-plane timestamp is when the runner observed the completed rollout,
not when it completed. Its target digest does not identify the serving image.
This file is diagnostic only, not `evidence.json` or a qualification receipt.

## No-always-on staging rule and activation hold

Idle staging/preview must carry **no recurring always-on runtime cost**. Start
staging only through a trusted pipeline-owned, finite-use window, verify the
exact tested SHA/environment before qualification, and stop through native
Container/DO lifecycle controls on completion or expiry. A runner's `always()`
cleanup is useful but cannot be the cancellation/runner-loss backstop. Production
behavior, probes and release gates are unchanged. Never add a host timer, idle
keepalive or scheduled probe that resurrects staging outside an authorized window.

**Rollout status: activation is not verified.** A merge does not deploy staging,
start a qualification window or prove activation. The staging-use protocol in
`wrangler/src/staging-lifecycle.ts` is gated by `STAGING_RUNTIME_POLICY=bounded`.
An authorized manual staging deployment and the live qualification, rollback
proof and measurement gates below remain necessary. Claim no savings until they
pass. See [First activation roll-forward bootstrap](#first-activation-roll-forward-bootstrap).

The protocol binds a finite window to staging, an exact Worker deployment and
container SHA, the current ownership epoch, and a workflow run/attempt. It
persists denial before teardown and before publishing a new grant. Rebinding
through a deployment or rollback keeps the original expiry; a retry cannot
extend it or steal a different consumer's window. Released attempts cannot be
reacquired. Native persisted expiry re-reads the current grant after DO
reconstruction; expired probes, ingress and SDK startup paths cannot revive the
container. Routine callers must request only their needed window; the runtime
ceiling accommodates a separately authorized four-ACTIVE-hour soak, not a
permanent staging session. A provider stop failure is unconfirmed cleanup, never
idle/zero-cost proof, and must be repaired through the existing incident path.
Unconfirmed acquire/release teardown persists a native stop-only retry after
15 seconds instead of waiting for the original grant expiry; repeated failures
retain successors and never authorize startup.

Replay end markers currently retain one small DO storage key per workflow
run/attempt without pruning. This storage-growth limitation is retained for this
rollout: deleting a marker without an independent replay horizon would let a
late retry mint another window. It is not ongoing Container/DO runtime-use
proof or a claim that storage is free.

### Attendance rollback predecessor

The [reviewed predecessor export](https://github.com/TogetherWeOwn/two-bot-next/pull/2479)
has exact takeover but no native staging-use expiry. An Actions cancellation
can release `staging-lifecycle` while the historical Worker still renews the
container. Keep this pair out of the shared staging route. The [PRE planner and
startup fixture](https://github.com/TogetherWeOwn/two-bot-next/pull/2481) covers
0473/0465 and retained 0475/0465 offline. The [serving identity
check](https://github.com/TogetherWeOwn/two-bot-next/pull/2482) requires one
reviewed SHA across the Worker and container.

The `container smoke` CI job rehearses an isolated Docker boundary with a
synthetic writer. A watchdog inside the container's PID namespace stops the
writer if the startup client disappears or startup stalls. The job also
verifies explicit stop and empty runtime state. The fixture has no network or
host file mounts.

#### Offline predecessor image verdict

Record **offline image liveness, identity and teardown verified** in the private
release task record when the verified predecessor image runs without network
access or a Discord token, `/health` and `/version` return 200, and the observed
build stamps match the verified bundle. Expect `/readyz` to return 503 with the
gateway and database parked. Confirm a clean exit and that the probe
container and disposable extracted files were removed before recording the
verdict. Keep receipt values and local paths in the private record.

Keep protected staging admission pending. The protected caller still needs
the exact archived Worker modules and image digest on a disposable Worker and
Container app with private ingress from first create. Verify the app's effective
synthetic database binding, ledger and schema for `0473/0465` and retained
`0475/0465` in separate reservations.
Full readiness also needs isolated gateway and REST fixtures with external
Discord egress denied. Require proof that the stop fence is armed before
startup, enforces the original expiry after runner loss, and blocks delayed
creates and legacy keepalives. The independent stop caller must be able to
stop the exact target and obtain settlement and stopped readback.
Use the existing [disposable exact PRE rehearsal](#disposable-exact-pre-rehearsal)
for protected admission and cleanup.

#### Disposable exact PRE rehearsal

Keep qualification pending until a protected caller can enforce private
creation and stop the exact runtime independently of the runner and the
historical Worker. The [target helper](../scripts/pre_target.py) only prepares
offline configuration and validates cleanup evidence.

The archived Worker omits `DISCORD_GATEWAY_URL` and `DISCORD_API_BASE` from
its Container startup environment. The direct-container fixture injects both
values into a shared loopback namespace. The [protected startup controller](../scripts/pre_start_stop.py)
refuses the archived upload before consuming the reservation. Private ingress
readback covers inbound access. Startup also requires independent proof that
the process receives both synthetic endpoints and that public egress is blocked.

1. Pin the protected [build-predecessor](../.github/workflows/build-predecessor.yml)
   workflow SHA, first-attempt run ID, artifact ID and ZIP SHA-256. Use the
   verified `build.json`, Worker modules and `image.oci.tar` from that same
   Actions artifact. Keep the verified local copy private and unchanged.
   Bind the authenticated first-attempt reservation to one disposable scope
   (for example `pre-fixture-test`), rehearsal run ID, original start time, and
   PRE shape (`0473/0465` or retained `0475/0465`). Pin the approved synthetic
   database and gateway fixture to that reservation.
   Before protected start, reconstruct the start inputs locally from those
   pins. Pass the private ZIP and saved, authenticated GitHub records to
   [`verify_predecessor_bundle`](../scripts/predecessor_bundle.py). Use the
   returned receipt and private material from that same ZIP. Build the approved
   `Target` from the reservation and use `make_config` with the operator's
   selected scope, rehearsal run, original start and shape to reconstruct the
   proposed config. Supply the selected synthetic service as `synthetic_service`.
   Pass the approved target, independently pinned producer run,
   current time, verified receipt, material directory and proposed config to
   [`admit_predecessor`](../scripts/predecessor_intake.py). A shared staging or
   production environment, a different synthetic binding, or an expired
   reservation stops preparation. Pass the returned config to
   [`assemble_worker_upload`](../scripts/pre_worker_upload.py) with the same
   target, time and material. Keep the upload paired with that `Target` for
   [`ProtectedPre.start`](../scripts/pre_start_stop.py), which performs its own
   live admission.

   With the inputs already local, these preparation steps need no cloud
   credentials. Run the same sequence against synthetic inputs from the repo
   root with an empty environment. Use the absolute path to an installed
   Python 3.11 or newer. This example resolves Python 3.12 before clearing
   the environment.

   ```sh
   pre_python=$(command -v python3.12) &&
     env -i PYTHONDONTWRITEBYTECODE=1 "$pre_python" -m unittest discover \
       -s scripts/ci -p test_pre_operator_inputs.py -v
   ```

2. Admit one rehearsal at a time on its own Worker, Container app and synthetic
   database. Keep ingress private from first create, with no shared staging app,
   production routes, public preview, or access to shared writers. Arm the
   independent stop fence before startup. The reservation expires 60 minutes
   after its original start. If the authenticated enclosing lease ends sooner,
   bind its original cutoff to the admitted start and enforce it at the effect
   boundary. The fence must stop the runtime and block delayed creates and
   keepalives even if the workflow disappears. Use the original reservation for
   stop and reconciliation after either cutoff.
3. For each PRE shape, record the exact Worker version UUID and annotation,
   Container app ID and running image digest, and health and readiness with
   the matching runtime stamps. Read back the exact app's effective synthetic
   database binding and verify the endpoint ledger and schema, including the
   approved retained `0475` timestamp where applicable. See the
   [identity and ledger checks](production-deploy.md#attendance-predecessor-identity-at-both-pre-endpoints)
   and the [direct-container fixture](../scripts/ci/predecessor_container_fixture.py).
4. Explicitly stop at completion or failure. Close admission, settle pending
   starts, revoke synthetic write access and remove the exact Worker. Before
   deleting the app, read back zero active and zero assigned instances while
   that app ID is still readable. If startup never created an app, require
   affirmative evidence of that outcome. Verify cleanup with a fresh, complete
   readback showing settled startup, no write access, no Worker or app, and
   both counts proved zero. Workflow status and resource disappearance alone
   leave stop unverified. See the [cleanup fixtures](../scripts/ci/test_pre_target.py).

The [dormant Container lookup](../scripts/pre_container_lookup.py) checks the
exact Get Application path, staging account, pinned app UUID and full PRE
reservation. A 404 counts only when the authenticated reader can attribute it
to the application handler's documented not-found result independently of the
provider's generic error envelope. Cleanup still requires separate evidence of
instance counts and startup settlement. [Get Application schema](https://github.com/cloudflare/api-schemas/blob/9a5e4d44bd74d90fa9e4822142b8eb67e4ba3c70/openapi.json)

The [dormant sweep workflow](https://github.com/TogetherWeOwn/two-bot-next/blob/b3e6030f0493683efd94413aacdd04379e45b2fb/.github/workflows/staging-pre-reaper.yml)
is intended as a scheduled cleanup fallback. Scheduled runs can arrive late
or be dropped. The staging release operator owns an unverified stop or cleanup
as a staging incident. Keep admission closed and qualification pending,
reconcile the exact reservation, and repeat cleanup with fresh inventory until
verification passes.

See [native Durable Object qualification](pre-hosting.md#replacement-artifact-with-native-scheduling) for
the provider checks for a replacement PRE artifact.

##### Startup refusal handoff

This handoff describes the dormant PRE contract. Keep rehearsal admission and
qualification pending until the protected workflow caller and provider adapter
are available under the existing gates. If protected stop is unavailable for
an existing reservation, record cleanup as unresolved in the private release
task record and track it as a staging incident with the staging release operator.

When the protected caller refuses startup or loses the create reply, keep
qualification pending. In the private release task record, retain the rehearsal
run and attempt, pinned predecessor artifact, full reservation (scope, run ID,
original start and PRE shape), original expiry, and start ID if confirmed.
Record the bounded refusal code if available and the last confirmed step, and
link the protected run and relevant jobs or receipts. Preserve independent
provider or runtime observations for that same reservation and start ID if
issued. Mark missing evidence and any unverified effects as unresolved. Keep
raw provider responses and credentials out of the record.

| Refusal evidence | Release decision to record |
| --- | --- |
| The source stamped on the currently serving Worker contains Cutover 0480 and the proposed rollback target source lacks it. | Ordinary rollback refuses the source pair even if the database has returned to PRE. Once the protected caller and qualified predecessor are available under the existing release gate, use the protected database classification. Confirmed expanded POST requires an authenticated guarded inverse before takeover. Confirmed original PRE follows the protected PRE path. [Protected recovery paths](production-deploy.md#recovery-after-the-protected-workflow-ships) |
| The pinned Worker and image lack independently verified exact takeover bound to this reservation. | Record that no compatible predecessor has been proved. Keep the release held and preserve any existing fence. Recovering the PRE schema leaves this decision open until the exact pair and its reservation-bound takeover are proved. [Predecessor identity and ledger checks](production-deploy.md#attendance-predecessor-identity-at-both-pre-endpoints) |

Record both findings if both apply. A protected return requires a qualified
predecessor and the existing approvals and evidence for the classified path.

The staging release operator keeps custody of that reservation through cleanup.
When protected stop is available, use it for the same reservation, including
when startup was refused before admission. If the start runner is gone or loses
authority, the separately authorized stop caller handles fencing, close and
settlement.
Retain the independent post-close proof that pending starts have drained or
cannot take effect and that recreation and restart are fenced. Keep the
reservation closed to startup. [Startup and stop contract](../scripts/pre_start_stop.py) ·
[Settlement evidence](../scripts/pre_admission.py).

Record the cleanup outcome in the same private release task record. Link the
fresh exact-target readback from step 4 and the direct zero-count proof for the
pinned app ID or affirmative proof the app was never created. If a registry
reference was reserved, link its
[separate disposition](production-deploy.md#check-the-shared-rollback-sha).
Record verified absence only where the evidence proves it. If proof is missing,
record the unresolved step and last confirmed observation there and track the
open cleanup as a staging incident under the same operator until fresh
verification passes.

##### Discord fixture transport

Run `python3 scripts/pre_discord_transport.py` as an operator preflight before
any hosted qualification create. It currently exits nonzero. The archived
Worker omits `DISCORD_GATEWAY_URL` and `DISCORD_API_BASE` from its Container
environment. Cloudflare documents application environment variables and
Container start options. The approved facility still needs evidence that both
values reach the unchanged process, that the loopback listeners run in its
network namespace, and that public Discord egress stays denied from the first
start through every restart. Require this evidence for the exact Worker and
image before replacing the preflight refusal. [Application configuration](https://developers.cloudflare.com/api/resources/containers/subresources/applications/methods/create/)
· [Container start](https://developers.cloudflare.com/containers/api/durable-object-container/#start)
· [Outbound traffic](https://developers.cloudflare.com/containers/configuration/outbound-traffic/#block-outbound-traffic)

For direct image evidence, the [local fixture](../scripts/ci/predecessor_container_fixture.py)
uses the admitted image and an isolated loopback namespace. It observes a
nonempty synthetic REST command sync and the gateway checkpoint independently
for both PRE shapes. Its `direct-container-only` receipt covers the Rust
process. Hosted qualification still requires the exact Worker invocation and
independent stop.

### Trusted client and receipt contract (partial wiring, not activated)

`wrangler/scripts/staging-use.mjs` is the pipeline client for the protocol.
`status` reads only the authenticated control path and neither acquires nor
starts staging. `observe` is also control-only: periodic readers sample only
an active window bound to the current deployment/SHA/epoch. A confirmed stopped,
unauthorized/released/expired runtime emits `intentional_idle`, never a healthy
sample; an unconfirmed stop or invalid authority fails. It never acquires,
renews, starts, probes or releases staging. The slow-burn workflow uses this
observer in a separate credential-isolated step and skips both issue writes and
cache saves during idle. Its five-minute cadence and active-use burn checks are
unchanged. Scheduled user-flow also observes instead of acquiring a window.
The production promotion's live staging-soak samples use one bounded grant
through baseline, measurement, final sampling and release; their exact-head live
qualification remains required.
`acquire`, `assert`, `ready`, `stop` and `release` pin the intended
`STAGING_USE_SHA`, `STAGING_USE_DEPLOYMENT`, `GITHUB_RUN_ID`,
`GITHUB_RUN_ATTEMPT` and absolute millisecond `STAGING_USE_EXPIRES_AT`. The
origin must be the approved staging workers.dev origin, with no path, query or
credentials. The dedicated `OWNERSHIP_CONTROL_TOKEN` stays on control requests,
never on the public readiness probe. HTTP redirects, oversized/malformed replies
and unknown provider errors refuse without printing remote bodies or secrets.

`ready` requires the matching active window, probes `/readyz` for the exact
Worker version and build SHA with all components ready, then rechecks the
ownership epoch and window. This is **additional** to the existing image/digest,
build/deploy identity and rollout qualification gates, not their replacement.
`release` confirms native stop, can repeat after expiry or partial acquisition,
and refuses a different run/attempt/window. It cannot renew an expiry.

`wrangler/scripts/staging-use-pipeline.mjs` composes that client. `begin` uses
authenticated control status to identify the currently owned build, persists and
exports a finite expiry **before** acquisition, then requires readiness on that
build. A deployment caller also supplies independently validated
`STAGING_USE_SHA` and `STAGING_USE_DEPLOYMENT`; a mismatch refuses before mutation.
The deploy job sets `STAGING_USE_ACQUIRE_ONLY=1` to authorize without a duplicate
readiness loop: its existing exact-rollout `verify` step still owns the readiness
verdict, including intentionally failing gateway drills. Acquisition alone never
certifies startup or qualification. Repeating the same workflow attempt keeps its
original expiry, including a partially prepared grant; a released/expired attempt
cannot begin again. The caller supplies `STAGING_USE_MINUTES` only for `begin`,
not as a renewal or an inherited consumer override.

`rebind` requires the caller's original expiry plus the intended deployment/SHA
from the independently validated deployment or rollback receipt. It refuses a
missing/released/different-run grant rather than minting new authority. `consume`
accepts the caller's exact deployment/SHA/expiry and only checks readiness: it
never discovers a substitute build, acquires or releases. `finish` uses the
current authenticated identity to release only that same run/attempt/window,
including after a rollback or expiry. A `not-owned` result means cleanup did not
stop a different attempt's singleton; it is **not** proof that this run never
acquired a grant, or that staging is now stopped/idle. The parent's release and
native expiry receipts supply the stop evidence.

Authenticated staging status GETs return a non-cacheable 503 with unknown state
if the Durable Object cannot answer within 10 seconds. This is neither readiness
nor proof of ownership or cleanup. `restore-check` and `finish` share a
180-second monotonic retry budget across their status reads; each request remains
bounded to 15 seconds. Other errors fail closed, and release POSTs are never
retried by this mechanism. Exhaustion leaves cleanup unconfirmed; native expiry
remains the backstop. The original expiry and identity checks are unchanged.

The staging Worker/container rollback now refuses a target unless its immutable
Worker-version bindings prove `STAGING_RUNTIME_POLICY=bounded`,
`TWO_DEPLOY_ENV=staging` and the receipt's exact `CONTAINER_RELEASE` SHA. Missing,
duplicate, secret-type or mismatched bindings refuse before any fence, Worker
restore or image rollout, even for `--dry-run`. A pre-stamp/always-on staging
target has no legacy bypass. Binding evidence is necessary, not sufficient:
reviewed target implementation and runtime/release acceptance remain mandatory.

The deploy's auto-rollback runs the helper and its nested client from the
workflow-head `tooling` checkout, never a historical deployed SHA's helper.
It passes the original `steps.use.outputs.expires_at`; it never chooses new minutes. Before mutation, `restore-check` asserts the
current run/attempt/window without probing the intentionally failed build. After
restore and ownership takeover, `rebind` authorizes and readies the restored
receipt's deployment/SHA under that **same** expiry; the unchanged consecutive
stable gate still runs afterwards. If the grant is missing, belongs to another
attempt, ended, or expires during restore, recovery fails closed rather than
minting extra time. Parent cleanup retains the original expiry and native
expiry remains the cancellation backstop. The extra projected receipts are
`auto-rollback-evidence.json.staging-use.jsonl` in the existing rollout artifact;
production rollback never invokes this staging contract.

The deploy, reusable voice/help, manual Worker/container drills, MCP proof and
production staging-soak workflows now declare the bounded contract. Scheduled
user-flow and slow-burn readers observe authority without starting or extending
it; confirmed idle skips live sampling and incident decisions, not active-use
checks. This is source integration; its merge is not an activation trigger,
recorded activation or live qualification. Exact-head Actions, live inventory, the
first-activation bootstrap and rollback proof, and independent review still gate
rollout. The wrappers replace no existing qualification. The binding checker
permits only an absent policy or the exact `"bounded"` value in staging with
`TWO_DEPLOY_ENV="staging"`; it rejects top-level, production and other named
environment placement and plaintext ownership-control tokens. The staging vars
carry `bounded`; no top-level, production or other environment sets it.

Every CLI invocation requires a pipeline-owned `STAGING_USE_RECEIPT` NDJSON path
and writes an attempt receipt before network activity, followed by a projected
success or fixed-code failure receipt. Upload these even on failed runs. Runtime
`staging_use` events separately record acquisition, explicit release and native
expiry/stop with UTC observation, run/attempt, immutable expiry, deployment/SHA,
epoch and confirmed/unconfirmed stop outcome. Native expiry receipts are the
runner-loss/cancellation evidence path when an artifact upload cannot execute;
an `authorized` receipt is not startup/readiness or zero-cost proof.

The required pipeline integration must hold one window and full-window exclusion
through **all** `deploy`, `user-flow-synthetic`, `voice-synthetic`,
`help-embed-synthetic` and `certify-promotion` jobs in the same `deploy-staging`
dispatch run. Reusable consumers must assert the caller's window without taking
the caller's lock or releasing it.
Standalone consumers and rollback use the same finite-use contract. That wiring
is present, but its exact-head live acceptance and the inventory/rollback gates
below remain required. Client and runtime source support alone is not a qualified
workflow or activation receipt.

### Full-window workflow and recovery semantics

`deploy-staging` holds the fixed, non-cancelling `staging-lifecycle` group at
workflow level, from baseline through all qualification jobs and
`staging-use-release`. No job inside it re-holds the group. Both standalone drills,
standalone voice/help, the manual MCP prove-out and the production promotion soak
use the same canonical group. The rollback-proof orchestrator does **not** hold
it while waiting for its child.
The read-only scheduled user-flow observer uses its independent job-level
`synthetic-user-flow-staging` queue: it cannot replace pending lifecycle holders.
The passive production sibling uses its own queue and never depends on staging.
Production probe code is unchanged.

The deploy job authorizes a 120-minute maximum window after receipt-validated
ownership transfer and before its unchanged rollout/readiness gate. It exports
the exact deployment/SHA and immutable expiry. All five qualifying jobs remain
in that same run; user-flow and certification reassert the window before
consumption. Release needs every consumer and runs after failures too. A cleanup
failure stays red; native expiry remains mandatory for cancelled or lost runners.

Called voice/help receive three required `workflow_call`-only string inputs from
`needs.deploy.outputs`; dispatch cannot inject an inherited grant. They use
provably disjoint per-run nested groups and a separate main-only
`environment: staging` job for authenticated readiness. The caller must pass both
`TWO_VOICE_SYNTHETIC_BOT_TOKEN` and `STAGING_OWNERSHIP_CONTROL_TOKEN` by name,
never `secrets: inherit`; declaring the control name in the callee alone does not
make the environment secret available on the called path. The control declaration
is required. Their live consumer job stays in `voice-synthetic`, references only
the test-bot credential, and never receives a control-token environment variable.
Standalone voice/help acquire at most 45 minutes under the canonical workflow lock
and release after their consumer,
even if it fails. Called jobs never acquire or release the parent's grant.
The manual [MCP prove-out](mcp.md#staging-prove-out) acquires and verifies at most
15 minutes under the same canonical workflow lock, then releases its original
expiry even after failed acquisition/readiness or proof. The existing MCP bearer
and ownership-control token stay on separate steps; the MCP proof sequence is
unchanged. `scripts/ci/test_staging_mcp_window.py` pins its lifecycle and credential
isolation in addition to the independent full-window deployment oracle.

Retain start/assert and stop/refusal artifacts for the run and attempt. Verify
on exact-head Actions that the existing staging control secret resolves in each
called staging job; a missing token fails closed, never warrants a new credential.

**Before a default qualification dispatch:** subject to existing holds and
authorization, check that `main` resolves to the intended merged 40-hex SHA
immediately before dispatch. Use `main` as the workflow ref and that exact SHA
as `sha` only if they match. If `main` has moved or the match cannot be verified,
stop; do not dispatch the older SHA as a recovery pin. A drill pin can redeploy
staging before the history guard fails it, and cannot produce B1 or a promotion
certificate. Verify the run's recorded `headSha` against the target too: the
pre-dispatch check does not lock `main`. A mismatch is not qualification.

**Reviewed-source qualification:** Dispatch `deploy-staging.yml` from protected
`main` with the full reviewed `sha`, `recovery_mode=verified`, the approved
stopped `recovery_pair` and `reviewed_plan=<run-id>@sha256:<archive-digest>` for
the exact source's protected read-only plan. Use a fresh attempt and existing
staging approval and holds. `bootstrap` takes this `sha` and plan, no pair. Leave recovery-pin, fault, fence and AutoMod switches off.

Under the staging lock, the deploy job checks both SHAs against protected main,
exact push CI, the plan against the fresh schema projection, the stopped pair
and Wrangler compatibility. Read-only drift jobs use the candidate. The deploy
gates use the protected workflow checkout and package the candidate. Workflow
or deployment tooling changes require a fresh dispatch. The candidate must
contain the latest successful staging source. A newer success supersedes a queued run.

Retain `reviewed-staging-source.json`, the rollout, certificate and stop receipts.
Check the run title's serving SHA and GitHub's workflow `head_sha` against the exact attempt.
Production selects the serving SHA with the same latest-outcome, soak and immutable artifact gates.

**Queued staging work:** Every holder uses `queue: max` and preserves the
running holder. The queue is bounded; admission order is not a freshness check.
After acquiring the lock, `deploy-staging` judges a plain run against its pin,
never `main`'s moving tip: it keeps its own workflow head (deploy tooling) and
deploys the source it was dispatched with, so a merge to `main` while it waits
cannot fail it, so no release needs a `main` freeze. Head and source must be
ancestors of `main`; a source other than the head needs `recover_prior_sha` or
`reviewed_plan`. A plain run without `recover_prior_sha` also runs
`scripts/staging_plain_pin_guard.py`, which refuses a rerun attempt and a source behind the latest
successful `deploy-staging` source. A recovery run keeps an older head only while deploy tooling matches `main` (`crates/` and `docs/` may advance); reviewed runs keep their own checks. Release with `reviewed_plan`. To recover a
prior main SHA, dispatch from current `main` with the full ancestor SHA and
`recover_prior_sha: true` ([voice heat backout](database-roles.md#voice-heat-staging-backout)).
This does not qualify as staging history. Do not rerun old workflow revisions
with the old single-slot policy; let existing holders and waiters settle before
using the measurement caller. Wait for all five qualifying jobs plus release
and retain the new attempt's receipts. Cancelled runs are not evidence; a
cancelled production soak still needs a fresh full-window measurement. No
scheduler or automatic redispatch is added. The independent five-minute observer
never grants a window.

**Reruns:** do not use **Re-run all jobs** or **Re-run failed jobs** for
qualification. Both create a new `run_attempt`; the deploy-called voice and help
synthetics intentionally refuse every rerun, even with fresh grants. A partial
rerun can also carry stale grant outputs. Do not copy another attempt's expiry,
reset the grant or renew it to bypass refusal. For recovery, follow the same
matching-head check above before a fresh dispatch. Wait for all five qualifying
jobs and release, and retain the fresh run's receipts.

Before activation, retain authorized live inventory for the staging and
production Worker versions, namespaces, Container applications/instances,
alarms/schedules, and active pipeline consumers. Inventory Neon suspend policy
and every shared database consumer too. A sleeping bot cannot establish that a
shared database or another consumer stopped billing. Unsupported controls are
real prerequisites, not permission to weaken active-use security, health or
qualification checks. A zero cron count does not prove there are no per-object
DO alarms; retain source inspection and runtime stop/expiry evidence for those.
A database endpoint's idle state or default-autosuspend setting does not identify
the Worker's secret-backed database or prove the effective suspend delay. Obtain
a non-secret provider/resource label and resolved policy, inventory its shared
consumers, and do not suspend shared compute on the bot's authority alone.

Retain a rollback receipt with the exact staging Worker version, immutable
image, SHA, ownership epoch, configuration and migration ledger. A rollback
target must preserve finite-use expiry; reverting to indefinite always-on staging
requires an explicit dated owner cost exception naming scope, recurring cost and
expiry/review date. No such exception is supplied here. Bootstrap/rollback
compatibility is resolved by the roll-forward rule below, before the merge.

### First activation roll-forward bootstrap

Activation requires an authorized `deploy-staging` dispatch with
`STAGING_RUNTIME_POLICY=bounded` in the staging vars. Apply the matching-head
check above before dispatch; stop if the intended merged SHA no longer matches
`main`. A merge alone does not activate the policy or establish a baseline.

- **Predecessors are not restore targets.** The currently deployed staging
  versions (v875, v876 and v877) predate the policy and are unbounded. They are
  never valid restore targets, because restoring one reverts to indefinite
  always-on staging. Only a dated owner cost exception could change this, and none
  exists.
- **The first bounded deploy has no restore target.** Automatic rollback refuses
  with `staging_restore_policy_unproved` before any mutation (fence, Worker
  restore or image rollout).
- **If a step fails after a successful deploy**, the bounded code is already
  serving and stops through release, native expiry and the constructor refusing
  ungranted legacy ticks. Expiry and stop receipts are the evidence; the red run
  never certifies the build.
- **If `wrangler deploy` itself fails**, remote state is unconfirmed. A lost
  response can follow an accepted publication; a failed command proves neither
  that the predecessor remained serving nor that bounded code was installed.
  Automatic rollback runs only when the deploy step reports success. Reconcile
  the actual serving Worker version/policy and Container rollout/image through
  authorized read-only inventory before recovery. Claim no stop or qualification
  from this branch; bounded roll-forward-only recovery still applies.
- **Recovery is roll-forward only.** Fix forward with a new bounded build. Never
  revert the policy or restore an unbounded version to recover.
- **Baseline B1.** The first run that passes all five qualifying jobs
  (`deploy`, `user-flow-synthetic`, `voice-synthetic`, `help-embed-synthetic`,
  `certify-promotion`) plus `staging-use-release` becomes baseline B1 and supplies
  the first rollback receipt.
- **Rollback proof before any savings claim.** A fault-injection deploy must show
  a finite rollback to B1 that keeps the original expiry and ends with confirmed
  stopped status. Until it passes, make no savings claim.
- **Later red builds.** An existing snapshot may select a prior bounded build that
  was red, since the policy bindings are what matter. The unchanged 18-pass stable
  restore gate still applies to it.

Keep exact-head Actions, applicable independent reviews, fresh inventory of the actual
database, shared policy and applied migration ledger, exact-head qualification,
and the `t0`, pre-7-day and post-7-day evidence below. A merge that would
deploy production or whose deployment cannot be ruled out needs owner approval
for the full PR head SHA. See
[production merge evidence](../CONTRIBUTING.md#production-merge-evidence).
The bootstrap sequence is a technical recovery decision, not approval to merge,
deploy production or waive missing qualification. Exact-SHA staging qualification
and the rollback drill remain required live activation evidence; a merge does not
start them.

At verified activation record UTC `t0`, actual resource/version/SHA identities,
finite expiry, exact-head startup/qualification evidence, stop/idle convergence
and rollback receipt. Immediately retain the separated staging pre-window
`[t0-7d,t0)` DO GB-s and Container hours; schedule the measurement follow-up at
`t0+7d` for `[t0,t0+7d)`. Keep production as a separate control. Report gross
usage, modeled monthly savings and invoice-confirmed savings separately, with
query schema/filters/units and incomplete or delayed data disclosed. Assignment,
merge or an unverified deployment is not `t0`.

## Step order and why

1. `preflight` -> `prepare` -> `wrangler deploy` -> `receipt` ->
   `deployment-takeover` -> `verify`.
2. Once `wrangler deploy` succeeds the new Worker version is already at 100%
   traffic. Ownership transfer does not choose what serves; it lets that version's
   singleton run the bot.
3. `receipt` (steps 3-4 below) needs only Wrangler's output file, local Docker and
   the Worker versions API, so it runs **before** ownership moves. A malformed,
   stale or wrong-environment receipt therefore never hands ownership to an
   unverified version (the first real run
   failed here, after takeover, because the receipt gate had never seen real
   Wrangler output).
4. `verify` (steps 5-7) needs an owning singleton: a parked singleton answers
   `/readyz` 503 by design, so rollout convergence and runtime readiness cannot be
   checked before takeover. `verify` repeats the receipt checks first.
5. If any step after a successful deploy with a
   successful snapshot fails (receipt validation, ownership takeover,
   `verify`, or the error-rate gate), the workflow attempts an automatic rollback to the pre-deploy
   snapshot (Worker version **and** container image, with takeover) via
   `scripts/worker_container_rollback.py`; `scripts/staging_rollout.py` only reports
   the failure. The helper refuses before mutation unless a finite-policy target
   and the original run/attempt grant are proved. Receipt validation and initial
   ownership takeover run **before** grant acquisition: their failures leave no
   expiry, so automatic rollback refuses with `staging_restore_window_missing`
   and recovery is roll-forward after reconciling remote state. This is not a
   successful restore or proof that the predecessor is still serving. When the
   grant exists, the rollback's own takeover can release a fence onto the restored
   version. A restored deployment still leaves the job red on `main`: the rollback
   restores service, it never certifies the failed build. There is deliberately **no
   automatic permanent fence**: a successful restore ends with takeover (`active`), so
   the next authorized deploy can hand off without a `release_fence` dispatch. When
   the `deploy` or `snapshot` step did not succeed there is nothing to restore, so no
   rollback is attempted and staging stays owned by whatever version holds it. When the
   rollback step itself fails or its stable gate never verifies, treat staging as
   unverified — it may still serve the failed build or sit fenced. A red downstream
   `voice-synthetic` job is separate: it runs after the deploy job and never triggers
   a rollback. Before any fresh deploy dispatch, inspect the
   `auto-rollback-evidence.json` in the `staging-rollout-evidence` artifact plus the
   current Worker identity (`/health` version header), `/readyz` readiness and
   ownership status, then fix the cause. For qualification, follow the fresh
   exact-SHA dispatch recovery above, subject to existing holds and authorization;
   do not rerun the failed workflow. Production deployment is governed separately
   by the [production promotion gate](production-deploy.md).

## Provenance chain

1. Admit the runtime archive published by `container smoke` on the exact
   serving SHA's latest successful main push CI attempt. The deploy verifies
   the GitHub Actions check and artifact identities, the archive SHA-256, and
   the loaded image's config digest, revision and architecture. The archive is
   retained for 30 days. For a current source, wait for the full check to
   finish before dispatching. If a partial rerun omitted the producer, rerun
   all jobs on that same push so the latest attempt publishes its own archive.
   An authorized prior-source pin can use its guarded source build when the
   authenticated attempt inventory shows the archive is absent or expired.
   The deploy fails before any staging mutation if admission fails.
2. Snapshot the existing application named `two-bot-next-twobotcontainer-staging`,
   its Durable Object namespace and rollout IDs. An absent or ambiguous
   application or an in-flight prior rollout fails closed. Generate a temporary
   JSON Wrangler config from the checked-in TOML. The
   staging build adds a root-owned, read-only identity file and OCI labels
   to the admitted image. The binary reports its compiled revision and the
   file's `build_id` (the staging run and attempt) and `deploy_id` (the
   `YYYY.MM.DD.N+sha7` value derived in-lane). A redeploy of the same SHA
   therefore still produces a new image identity. Pins to main commits that
   predate the archive producer use that source's Dockerfile and compiled
   identity. Prepare also requires the
   `CF_VERSION_METADATA` version-metadata binding in the staging config and sets
   `rollout_kind: full_auto`. After the gates judge, the record step stores the
   deploy as a GitHub Deployment with `environment` set to `staging` carrying
   the deploy ID — never a tag or Release — after the auto-rollback, so its
   failure fails the run red with the service already restored. Both ID steps
   run reviewed tooling from the workflow's own
   commit, so a pinned drill deploys a commit whose checkout may predate the
   script. The error-rate rollback wrapper sends both `recover_prior_sha` and
   `inject_error_rate_spike`. With those inputs, prepare runs from the workflow
   checkout and reads the pinned candidate's Wrangler config and Dockerfile
   paths. The rehearsal's receipt validation, rollout verification and error-rate
   gate use the candidate checkout. Automatic rollback and staging-window release
   use the workflow checkout. Other prior-source recovery dispatches need a
   candidate prepare script that reads
   `STAGING_SOURCE_SHA` when the workflow and serving SHAs differ. Reviewed
   qualification runs the deploy job's gate scripts from the workflow checkout.
3. Read the **fresh** `WRANGLER_OUTPUT_FILE_PATH` NDJSON only after Wrangler exits
   successfully. Every Wrangler invocation appends its own `wrangler-session`
   record, and `wrangler-action` runs `wrangler --version` before deploying, so
   the file holds several sessions. The action selects its exact CLI version
   from the deployed checkout's lockfile after `npm ci`, so an older pinned drill
   uses that commit's CLI and receipt guard.
   Require at least one session, all pinned to that checkout's version (currently
   4.168.0) with record version 1, exactly one `deploy` invocation and every other
   session exactly `--version` or `-v`, and exactly one staging deploy record
   with the expected Worker name, fresh timestamp and concrete Worker version.
   The `receipt` step runs this check **before** `deployment-takeover`, so
   ownership never moves to a deploy whose receipt is invalid; `verify` repeats
   it. Raw session arguments/log paths are never published. A failure prints,
   after the fixed gate code, only an allowlisted diagnostic: record-type counts,
   session class counts (deploy / probe / other), each session's record/Wrangler
   version, and which deploy-record checks failed. A verify failure after the
   first control-plane poll also prints the last rollout/readiness observation
   (fixed vocabulary only).
4. Resolve that exact Worker version's `TWO_BOT`/`TwoBotContainer` namespace through
   the versions API and match it to the application. Find the unique local
   Cloudflare registry tag for the expected application and Worker UUID prefix;
   inspect **only** its two provenance labels and RepoDigests. Labels must match
   the build receipt, and the image must be an immutable `@sha256:` digest.
   Registry account namespaces are opaque; they are not assumed to equal the
   Cloudflare account ID. A missing/ambiguous tag or digest fails closed.
5. Select exactly one rollout created after the baseline, not present in its IDs,
   with that exact target digest. Never select `result[0]` or infer newest-first
   ordering. Pin the rollout ID for subsequent polling. Competing/multiple new
   rollouts, replaced/reverted states, unknown schemas and identity drift fail.
6. Require the pinned `full_auto` / `rolling` rollout to complete with finished
   steps, converged instance progress, and one active/healthy singleton with no
   failed/starting/scheduling instances. The rollout's `current_*` fields describe
   the **before** configuration, not an acknowledgement of the target. Verify the
   application's actual configuration digest separately. If the completed rollout
   is otherwise exact but the control-plane `active` counter still reads 0 while
   `healthy` reads 1, `verify` accepts it only after two consecutive full passes:
   each pass still requires the exact Worker at 100% traffic, `/readyz` 200 with
   all components ready and the exact compiled revision/build ID, `/health` 200
   with the exact Worker version, and a control-plane recheck that accepts either
   completed counter shape (converged or lag) with identity unchanged. Any
   non-passing poll resets the streak. The success evidence records
   `"active_lag": true` on this path. The application listing is read separately
   from the rollout record and can briefly trail it. A target digest in the listing
   is accepted normally; a stale listing is accepted only when its digest matches the
   completed rollout's verified previous-image digest, the listing has never shown
   the target during this verification, a final rollout-list read finds no newer
   rollout, and the exact Worker passes the runtime probes. On the active-lag counter
   shape, that listing-lag acceptance still requires two consecutive full passes.
   Successful stale-listing acceptance records `"application_listing_lag": true`.

   After validating pinned rollout completion, require an authenticated stop receipt with
   `running: false`, even at zero instances: an alarm may have started the prior build.
   Only post-stop probes certify the exact Worker, revision, build and deploy ID; they can
   cold-start the replacement. Zero or starting counters retry within the same deadline.
   A busy status GET may retry within budget; send the stop POST once and fail if unconfirmed.
   Stop preserves the grant and its expiry for automatic rollback and final release.
   Historical recovery pins use their own checkout's verifier; pins predating this change
   cannot supply fresh-stop evidence.

   A stale listing that is not verified as the rollout's previous image fails as
   `application_image_drift`. For a verified previous-image listing that has not
   yet passed the runtime probes, `verify` keeps polling (last observation
   `application_image=stale`) up to twenty-four polls or until the verify
   deadline, whichever comes first. The deadline defaults to 600 seconds and can
   be shortened with `--verify-timeout-seconds` (1–600); the cap avoids extending
   the workflow's cleanup budget. Successful evidence records
   `verification_elapsed_seconds`, measured from the start of verification. The
   stale-poll cap does not interrupt an in-progress active-lag confirmation; it
   can still complete its required second full pass. If the deadline ends while
   the last known listing is still stale—including when a deadline-bounded
   control-plane read times out after it—the gate fails closed as
   `application_image_drift`. A gateway failure named in
   the last observation keeps `rollout_timeout`, because the rollback triggers key on it.
   A drift failure (also raised if the listing stops matching on the final re-read)
   prints a fixed-vocabulary diagnostic: `listing_image=target|baseline|other` (where
   the listing points, `baseline` being the pre-deploy image), `app_version=behind|equal|ahead`
   when the listing reports a version, and `later_rollouts=<n>` with
   `latest_later=<status>:<target|baseline|other>` when a rollout created after the
   pinned one exists. `listing_image=baseline` with a later `completed:baseline`
   rollout means the control plane reverted the application after the pinned rollout
   completed. A baseline listing is accepted only if the gate never saw the target
   during this verification and the final rollout-list read found no newer rollout;
   `later_rollouts=0` alone does not establish that history. Digests, configurations
   and ids are never printed.
7. Require the intended Worker version at 100% traffic, `/readyz` **200** with all
   components ready and the exact compiled revision/build ID, and `/health` 200.
   Both responses carry `x-two-worker-version`, overwritten by the outer Worker
   from its `CF_VERSION_METADATA` staging version-metadata binding—not trusted
   from the container. Re-read rollout/Worker control-plane state after the
   runtime probes.

## Auto-rollback image completion

The staging auto-rollback's `worker_container_rollback.py` pins the newly created
rollback rollout ID, target version and snapshot image digest. A completed rollout
with finished steps, one updated instance, and converged or already-supported
active-lag counters completes the image leg even if the separate application
listing still shows the previous image. Replaced/reverted rollouts and identity
or image drift still fail closed. Production retains its application-listing
check.

A valid stale Worker readback does not block the image POST while fenced; split
traffic, unrelated versions and read errors do. Neither POST is retried. After
image convergence, the target Worker must serve 100% within seven reads, ten
seconds apart.

Image completion is not rollback success: ownership takeover and the existing
18 consecutive passing `/health` and `/readyz` polls still follow. Those polls
require the restored Worker version, expected build revision (subject to the
existing pre-stamp exception), and `gateway=ready`; any miss resets the streak.
Before takeover and after the probes, verify the pinned rollout, application and
history. Accept only the previous digest as listing lag, and only if the listing
has never shown the restore digest and no newer rollout exists. Early drift keeps
staging fenced; late drift prevents a success receipt. The drill requires a restore
rollout ID distinct from both the snapshot and forward rollout IDs.

If the image leg times out, the log and failure evidence name the unmet condition
as `waiting_for=target_version|rollout_completion|counters_or_progress|application_image`.
The evidence file records `failure: image_rollout_timeout` and `image_restore_wait`,
never a successful stable gate or a raw application configuration. `application_image`
is only a production wait condition. Failure evidence is not a successful drill.

## Rollback drill: injected gateway failure (staging only)

The one supported way to prove the auto-rollback end to end is a manual
staging dispatch with the drill switch on:

```sh
gh workflow run deploy-staging.yml --ref main -f inject_gateway_failure=true
```

`inject_gateway_failure` is a `workflow_dispatch`-only boolean (default
false; `deploy-production` never reads it). The
prepare step turns it into `--inject-gateway-failure` for
`scripts/staging_rollout.py`, which writes
`TWO_GATEWAY_READINESS_FAIL_INJECTION = "1"` into the **generated**
per-deploy staging config only — never a committed `wrangler.toml` var
(`wrangler/scripts/check-env-bindings.py` rejects it in every vars table).
The Worker forwards the switch into the container only while its
`TWO_DEPLOY_ENV` marker is exactly `staging` (a staging-vars-only binding),
and the Rust readiness fence repeats both checks before reporting the
gateway `down` on the real `/readyz` path. The gateway itself keeps
running; only readiness fails, in the exact component shape the gate
already rejects. With the switch off, absent, misspelled, or on any
non-staging deployment, nothing changes.

Expected drill shape: deploy and ownership takeover succeed, `verify`
fails because the new build serves `/readyz` 503 with `gateway: down`,
and the auto-rollback step restores the pre-deploy Worker version **and**
container image (with takeover). The run stays red by design — the
rollback restores service, it never certifies the injected build. The
next ordinary staging deploy generates its config without the switch, so
nothing needs to be switched off afterwards.

Evidence to capture from the drill run:

- the run URL and the exact head SHA it deployed;
- the pre-deploy snapshot printed by the snapshot step (Worker version +
  container image) and the uploaded `staging-rollout-evidence` artifact,
  whose generated `staging-deploy.json` shows the injected staging var;
- the `auto-rollback-evidence.json` from the same artifact naming the
  restored Worker version and image;
- a post-rollback `/readyz` read: 200, all components ready, previous
  build revision.

Stop conditions: do not start the drill while the schema or roles gates
are red (fix drift first, or the drill proves nothing about readiness);
do not re-dispatch to "retry" a drill whose rollback step failed or whose
post-rollback `/readyz` is not 200 (staging may be fenced — diagnose from
the artifact first, never release the fence to force a rerun); never
dispatch `deploy-production` as part of the drill.

## Rollback drill: rehearsal error-rate spike (staging only)

The error-rate gate proves its own fail-to-rollback chain the same way,
without live traffic and without a new secret:

```sh
gh workflow run deploy-staging.yml --ref main -f inject_error_rate_spike=true
```

`inject_error_rate_spike` is a `workflow_dispatch`-only boolean (default
false; `deploy-production` never reads it). At the `error_rate_gate` step,
the pinned dispatch-only expression binds `INJECT_ERROR_RATE_SPIKE`. The step passes
`--rehearsal-firing '["rest_5xx_rate"]'` to
`wrangler/scripts/promotion-error-gate.mjs`, which judges it through the
real `evaluatePromotionGate` helper and exits non-zero, so the existing
auto-rollback step restores the pre-deploy Worker version **and**
container image. The run stays red by design, exactly like the gateway
drill. Capture `error-rate-gate.json` (mode `rehearsal`, verdict `fail`)
from the `staging-rollout-evidence` artifact alongside the rollback
evidence above. This rehearsal proves the gate-to-rollback wiring; it is
not proof of live 5xx enforcement, which additionally needs the
`STAGING_METRICS_SCRAPE_TOKEN` secret (see
[runbook-observability](runbook-observability.md)).

## Bounds and fail-closed cases

The verification phase has a default ten-minute deadline, ten-second network socket
bounds, bounded response sizes and five-second convergence intervals. Docker
inspection has twenty-second subprocess bounds. Readiness 503 is a truthful
parked process, **never** successful deployment acceptance. SDK/API failures and
HTTP error bodies are not printed. Only fixed gate error classes are reported.
Credentials are read from the existing deployment environment; auth failures stop
without retrying with another credential or requesting extra grants.

The helper intentionally targets the pinned rolling API profile. A future
`new_instances` profile needs an explicit, fixture-tested implementation; absent
counters are not defaulted to zero. Rollout listing is bounded to 100 rows. The
pinned client documents a `last` input but does not establish a trustworthy
next-cursor/ordering contract, so a saturated page fails with
`rollout_snapshot_truncated` rather than pretending the baseline is complete.
First-deploy/bootstrap and no-new-rollout cases also fail; they are not evidence
that a new revision was rolled out. The first bounded activation is handled by the
[roll-forward bootstrap](#first-activation-roll-forward-bootstrap), not by this
gate's rollback. No automatic rollback or secret mutation is
performed by `scripts/staging_rollout.py` itself; rollback is a workflow step that
invokes `scripts/worker_container_rollback.py`. The local baseline receipt is
type- and shape-validated before `select_rollout`, `receipt` or `verify` acts
on it; any malformed member refuses with the single fixed token
`invalid_baseline_receipt`. Required members are `started`, `application_id`,
`namespace_id`, `revision`, `build_id`, `deploy_id` and `rollout_ids`. `deploy_id`
must be canonical `YYYY.MM.DD.N+sha7` (a real date, positive sequence without
leading zeros, lowercase seven-hex revision). `started` must be a finite positive timestamp
(the producer writes `time.time()`), and a decodable-but-non-object receipt
file (a JSON list, null, or string) refuses with the same token.

On success the job prints an allowlisted receipt: application/rollout/Worker
version, target application version, immutable image digest, build revision/ID and
HTTP statuses. Raw Cloudflare configurations can include env values and are never
saved as artifacts. Temporary baseline/config/NDJSON files stay in runner scratch.

## Read-only recovery inventory

The staging owner dispatches `staging-ownership-status.yml` on protected `main`
with `inventory=true` for each receipt. To include an existing authenticated plan,
substitute its run ID for `PLAN_RUN_ID` below.

```sh
gh workflow run staging-ownership-status.yml -R TogetherWeOwn/two-bot-next \
  --ref main -f inventory=true -f plan_run_id="$PLAN_RUN_ID"
```

The inventory checks its first-attempt Actions run against the pinned workflow
SHA before reading and again before publishing. If `main` advances, the dispatch
must still be a protected-main ancestor. The inventory also requires a complete
comparison showing no changes to the inventory or plan workflow or executable
inventory tooling. An oversized comparison or one that reaches GitHub's
300-file limit cannot prove this. If GitHub cannot prove it or reports
`status_dispatch_superseded`, use a new dispatch from `main` after reviewing the
current controls. Reruns are refused.

The staging job brackets an authenticated
no-start ownership GET with two provider reads. Both samples must agree on the
100% serving Worker version, bounded policy, Durable Object namespace, and
newest completed rollout with a digest matching the application's configured
image. The serving Worker must be the active owner. The receipt records
its epoch and whether the container was running.

Supply `plan_run_id` to authenticate the plan and both clean ledgers through
cutover 0481 and store 0478 or later. The Worker fingerprints the host,
database and exact branch pin of its direct `*.pg.psdb.cloud` binding
without connecting. Only `sslmode` and `channel_binding` options are
supported. A match yields `full_tuple`. Authenticate the
`staging-recovery-status-<run_id>-1` artifact from that successful inventory run.
Match `workflow_sha` and `workflow_run_id` to the Actions run. Verify the serving
SHA and Worker/image pair independently against the intended candidate, verify
the exact plan run/artifact/digest, and require `ownership.running` to be `false`
for a stopped receipt. The plan and serving SHA can precede the workflow SHA.
The receipt describes the observation window. Any staging write still needs its
own exclusive admission and live checks.

`provider_only` attests provider and owner data when the Worker lacks
fingerprint support or the plan is omitted. A supporting Worker refuses
a mismatch. Recovery requires a fresh plan and a separate check of the
predecessor against both ledgers. If none qualifies, use the separately
authorized baseline transition.

In `standard` mode, the operator runs
`scripts/ci/staging_rollback_compatibility.py` with the verified clean plan's
source SHA and the forward and recovery source SHAs before dispatching a rollout
that may restore the predecessor. The script compares both migration trees byte
for byte.

In `verified` mode, the protected workflow runs this comparison automatically
while preparing the pinned stopped predecessor, before replacing it. The
workflow also checks the recovery pair, database binding and runtime acceptance.

### Recover a baseline when the serving pair is incompatible

1. Confirm the approved fingerprint and successful cutover 0475/0481 and store
   0478 in the exact-source plan. Require a fresh clean plan after any authorized apply.
2. Confirm the stopped predecessor's window is released or expired. Dispatch
   `bootstrap` on current `main`. The authenticated GET must prove the exact
   serving Worker's binding and startup guard before takeover or acquisition.
3. Bootstrap stays red and excludes the predecessor from rollback. Reconcile
   publication with read-only inventory. Confirm the window ended and staging stopped.
4. After rollout, readiness, error-rate and release checks pass, authenticate
   the protected artifact and set `recovery_pair` to its `UUID@sha256:digest`.
   Dispatch `verified` to check both migration trees and the pinned stopped pair
   before replacement. Unconfirmed acquisition skips rollback. Confirm release
   or expiry and stopped state before rolling forward. A confirmed grant
   permits rollback to the pinned pair within its original expiry.

## Verification boundaries

Offline standard-library fixtures exercise selection, schema/error handling,
build identity and runtime acceptance; Worker tests exercise the installed
Container SDK and spoof-resistant version header. Rust readiness tests check
compiled provenance. These fixtures do not prove a live Cloudflare rollout,
staging recovery, Discord reconnect or migration completion. A merged deployment
must pass the actual staging job; production cutover remains separately gated.

Pinned source contracts:

- [ApplicationRollout](https://github.com/cloudflare/workers-sdk/blob/dfd962fc07f61a3fbdd748d6bf073a49651efa75/packages/containers-shared/src/client/models/ApplicationRollout.ts)
- [RolloutsService](https://github.com/cloudflare/workers-sdk/blob/dfd962fc07f61a3fbdd748d6bf073a49651efa75/packages/containers-shared/src/client/services/RolloutsService.ts)
- [Wrangler image build/push](https://github.com/cloudflare/workers-sdk/blob/dfd962fc07f61a3fbdd748d6bf073a49651efa75/packages/containers-shared/src/build.ts)
- [Structured output](https://github.com/cloudflare/workers-sdk/blob/dfd962fc07f61a3fbdd748d6bf073a49651efa75/packages/workers-utils/src/output.ts)
- [Worker version metadata](https://developers.cloudflare.com/workers/runtime-apis/bindings/version-metadata/)
